// The golden build's wall gate (launcher/golden/provision.sh, step c), run on its own: the two
// functions are cut out of the script and run by /bin/sh with everything they call stubbed, so
// nothing is sent, nothing waits, and no VM is needed. The rest of the script is never run.

import Darwin
import Foundation

/// The text of the shell function `name`: from its `name() {` to the first `}` in column one.
private func shellFunction(_ name: String, in script: String) -> String? {
    guard let start = script.range(of: "\n\(name)() {\n"),
          let end = script.range(of: "\n}\n", range: start.upperBound..<script.endIndex) else { return nil }
    return String(script[script.index(after: start.lowerBound)..<end.upperBound])
}

/// The stubs keep a fake uptime in a file, since the functions read it in subshells: `sleep`
/// moves it by its argument and a probe left unanswered by the 2 s it would have waited. `date`
/// steps a day back or forward at each call, and leaves a mark. PROBES is one letter per probe,
/// `s`ilent or `a`nswered, the last one repeating. CLOCK is `ok`, or what a broken read does,
/// and the clock breaks after READS good reads.
private let stubs = #"""
set -eu
gateway=192.0.2.1
echo 1000 > uptime; echo 0 > reads; echo 0 > probes
bump() { echo $(( $(cat "$1") + $2 )) > "$1"; }
date() { : > date-called; if [ $(( $(cat reads) % 2 )) = 0 ]; then echo 1; else echo 9999999999; fi; }
sleep() { bump uptime "$1"; }
net_ready() { [ "$NET" = up ]; }
perl() {
  case "$*" in
    *Time::HiRes*)
      bump reads 1
      if [ "$CLOCK" != ok ] && [ "$(cat reads)" -gt "$READS" ]; then
        case "$CLOCK" in
          fails) return 2 ;;
          empty) return 0 ;;
          words) printf 'not a clock' ;;
          negative) printf '%s' -1 ;;
        esac
        return 0
      fi
      printf '%s' "$(cat uptime)" ;;
    *)
      bump probes 1
      n=$(cat probes)
      [ "$n" -le "${#PROBES}" ] || n=${#PROBES}
      [ "$(printf '%s' "$PROBES" | cut -c"$n")" = s ] || return 1
      bump uptime 2 ;;
  esac
}
"""#

@MainActor
func testWallGate(_ t: Harness, _ scratch: Scratch, provision: String?) {
    // The path comes from test.sh's own arguments; a missing file fails, never skips.
    guard let provision, let text = try? String(contentsOfFile: provision, encoding: .utf8),
          let clock = shellFunction("uptime_seconds", in: text), let gate = shellFunction("wall_gate", in: text) else {
        t.check("provision.sh's wall gate is readable", false, provision ?? "no path")
        return
    }

    struct Run { let code: String, probes: Int, elapsed: Int, askedDate: Bool }
    var made = 0
    func run(net: String = "up", probes: String, clock how: String = "ok", after reads: Int = 0) -> Run? {
        made += 1
        do {
            let dir = try scratch.dir("wall-gate-\(made)")
            // Called as provision.sh calls it.
            let script = "cd '\(dir.path)'\nNET=\(net) PROBES=\(probes) CLOCK=\(how) READS=\(reads)\n" + stubs + "\n" + clock + gate
                + "gate=0\nwall_gate || gate=$?\necho \"$gate $(cat probes) $(cat uptime)\"\n"
            let file = try scratch.write(dir.appendingPathComponent("gate.sh"), Data(script.utf8))
            // The bound is for a gate that never ends, which is a failure.
            guard let (code, out) = runCheckCommand(["/bin/sh", file.path], timeout: 60), code == 0 else { return nil }
            let words = String(decoding: out, as: UTF8.self).split(whereSeparator: \.isWhitespace).map(String.init)
            guard words.count == 3, let n = Int(words[1]), let up = Int(words[2]) else { return nil }
            return Run(code: words[0], probes: n, elapsed: up - 1000,
                       askedDate: pathExists(dir.appendingPathComponent("date-called")))
        } catch {
            t.check("wall gate fixtures", false, "\(error)")
            return nil
        }
    }

    let silent = run(probes: "s")
    t.check("three probes unanswered in a row are a wall", silent?.code == "0" && silent?.probes == 3, "\(String(describing: silent))")
    let broken = run(probes: "ssas")
    t.check("an answer starts the count again", broken?.code == "0" && broken?.probes == 6, "\(String(describing: broken))")
    let open = run(probes: "a")
    t.check("a gateway that answers is no wall, at 120 s of uptime", open?.code == "1" && open?.elapsed == 120,
            "\(String(describing: open))")
    let alone = run(net: "down", probes: "s")
    t.check("no address by 120 s of uptime is 2, and nothing was sent",
            alone?.code == "2" && alone?.elapsed == 120 && alone?.probes == 0, "\(String(describing: alone))")
    t.check("the gate never asks the wall clock", [silent, broken, open, alone].allSatisfy { $0?.askedDate == false })

    // Every probe would be a miss, so only the clock keeps these from reporting a wall.
    for how in ["fails", "empty", "words", "negative"] {
        for reads in [0, 1, 3] {
            let r = run(probes: "s", clock: how, after: reads)
            t.check("a clock that breaks (\(how)) after \(reads) reads is no wall", r?.code == "1" && (r?.probes ?? 9) < 3,
                    "\(String(describing: r))")
        }
    }

    // The function against this Mac's own perl.
    let before = Int(MonotonicTime.now().uptime)
    let read = runCheckCommand(["/bin/sh", "-c", "set -eu\n" + clock + "uptime_seconds"], timeout: 30)
    let after = Int(MonotonicTime.now().uptime)
    let said = read.flatMap { Int(String(decoding: $0.1, as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines)) }
    t.check("the system perl reads the uptime clock", read?.0 == 0 && said.map { (before...after).contains($0) } == true,
            "\(before) \(String(describing: said)) \(after)")
}
