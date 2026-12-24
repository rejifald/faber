// No wait, timeout or elapsed time depends on the wall clock (Shared/MonotonicTime.swift).

import Darwin
import Foundation

/// `sources` is launcher/, for the scan; nil skips it.
@MainActor
func testMonotonicTime(_ t: Harness, sources: String?) {
    testMonotonicReading(t)
    testDeadlinesAcrossAClockStep(t)
    testTimedLock(t)
    testNoWaitUsesADate(t, sources: sources)
}

@MainActor
private func testMonotonicReading(_ t: Harness) {
    // The two clocks it must agree with: uptime, which Rust's Instant reads, and DispatchTime,
    // which its `secondsLeft` is handed to.
    let before = clock_gettime_nsec_np(CLOCK_UPTIME_RAW)
    let reading = MonotonicTime.now()
    let after = DispatchTime.now().uptimeNanoseconds
    // A microsecond either way for the conversions to and from seconds.
    t.check("a reading is the machine's uptime",
            reading.uptime >= Double(before) / 1e9 - 1e-6 && reading.uptime <= Double(after) / 1e9 + 1e-6,
            "\(before) \(reading.uptime) \(after)")

    let start = MonotonicTime(uptime: 100)
    t.check("a deadline is later by its seconds", start + 1.5 == MonotonicTime(uptime: 101.5) && start < start + 1.5)
    t.check("elapsed seconds", (start + 7).seconds(since: start) == 7 && start.seconds(since: start + 7) == -7)
    t.check("a deadline that has passed has nothing left", (MonotonicTime.now() + -5).secondsLeft == 0)
    let left = (MonotonicTime.now() + 60).secondsLeft
    t.check("a deadline ahead has its time left", left > 50 && left <= 60, "\(left)")
}

/// A machine with both clocks: time passing moves both, a step moves the wall clock alone.
private final class FakeClocks: @unchecked Sendable {
    private let lock = NSLock()
    private var uptime = MonotonicTime(uptime: 20)
    private var wall = Date(timeIntervalSince1970: 1_760_700_000)

    var now: MonotonicTime { lock.withLock { uptime } }
    var date: Date { lock.withLock { wall } }
    func pass(_ seconds: TimeInterval) {
        lock.withLock {
            uptime = uptime + seconds
            wall += seconds
        }
    }
    func step(_ seconds: TimeInterval) { lock.withLock { wall += seconds } }
}

@MainActor
private func testDeadlinesAcrossAClockStep(_ t: Harness) {
    let d = AgentDeadlines(ready: 600, reply: 1.5, started: 120, verified: 300)
    func timesOut(_ m: AgentPhaseMachine, _ clocks: FakeClocks) -> Bool {
        do {
            try m.checkDeadlines(now: clocks.now)
            return false
        } catch {
            return error as? AgentViolation == .timeout
        }
    }
    func proven(_ clocks: FakeClocks) throws -> AgentPhaseMachine {
        var m = AgentPhaseMachine(deadlines: d, since: clocks.now)
        _ = try m.observe(AgentStatus(.ready))
        try m.probeReplied(sent: 3, count: 3)
        return m
    }
    for (name, step) in [("forward", 86_400.0), ("back", -86_400.0)] {
        do {
            for (what, limit) in [("ready", d.ready), ("started", d.started), ("verified", d.verified)] {
                let clocks = FakeClocks()
                var m = what == "ready" ? AgentPhaseMachine(deadlines: d, since: clocks.now) : try proven(clocks)
                if what == "started" { m.begun(at: clocks.now) }
                if what == "verified" { m.verifying(at: clocks.now) }
                let began = clocks.date
                clocks.step(step)
                clocks.pass(limit - 1)
                t.check("a step \(name) does not end \(what) early", !timesOut(m, clocks))
                clocks.pass(2)
                t.check("a step \(name) does not put \(what) off", timesOut(m, clocks))
                t.check("the wall clock did step \(name)", clocks.date.timeIntervalSince(began) == step + limit + 1)
            }
        } catch {
            t.check("clock step fixtures", false, "\(error)")
        }

        let clocks = FakeClocks()
        let watch = UpdateWatch(read: { [:] }, run: { _, _ in (0, Data()) }, console: { _ in }, now: { clocks.now })
        clocks.step(step)
        clocks.pass(5)
        watch.tick()
        t.check("a step \(name) does not change the watch's elapsed seconds", watch.restores.first?.after == 5,
                "\(String(describing: watch.restores.first))")
    }
}

@MainActor
private func testTimedLock(_ t: Harness) {
    let lock = TimedLock()
    lock.lock()
    let started = MonotonicTime.now()
    t.check("a held lock is not taken", !lock.lock(within: 0.05))
    t.check("…and was waited for", MonotonicTime.now().seconds(since: started) >= 0.05)
    lock.unlock()
    t.check("a free lock is taken at once", lock.lock(within: 0))
    lock.unlock()
}

/// Every place the shipped sources may name the wall clock: each records or logs a moment.
private let wallClockUses: [(file: String, code: String)] = [
    ("Support.swift", "func logTimestamp(_ date: Date = Date())"),
    ("Support.swift", "date.timeIntervalSince1970"),
    ("Support.swift", "func stamped(_ line: String, on: Bool = timestampLines, at date: Date = Date())"),
    ("Supervisor.swift", "startedUnix: min(UInt64(max(0, Date().timeIntervalSince1970)), maxUnix)"),
]

/// The type keeps a date out of the waits that take a MonotonicTime. This keeps a new wait from
/// being built on a date beside them.
@MainActor
private func testNoWaitUsesADate(_ t: Harness, sources: String?) {
    guard let sources else {
        t.skip("the wall clock scan", "no path given (test.sh passes launcher/faber-vm.entitlements)")
        return
    }
    let clock = #"\b(NS)?Date\b|timeIntervalSince|addingTimeInterval|CFAbsoluteTime|DispatchWallTime|wallDeadline|gettimeofday|CLOCK_REALTIME"#
    let root = URL(fileURLWithPath: sources)
    var scanned = 0
    var used = Set<Int>()
    for dir in ["Sources", "Shared", "agent/Sources", "agent", "main", "golden"] {
        let at = root.appendingPathComponent(dir)
        let names = (try? FileManager.default.contentsOfDirectory(atPath: at.path)) ?? []
        for name in names.sorted() where name.hasSuffix(".swift") {
            guard let text = try? String(contentsOf: at.appendingPathComponent(name), encoding: .utf8) else {
                t.check("\(dir)/\(name) is readable", false)
                continue
            }
            scanned += 1
            for (n, line) in text.components(separatedBy: "\n").enumerated() {
                let code = line.components(separatedBy: "//")[0]
                guard code.range(of: clock, options: .regularExpression) != nil else { continue }
                if let i = wallClockUses.firstIndex(where: { $0.file == name && code.contains($0.code) }) {
                    used.insert(i)
                } else {
                    t.check("\(dir)/\(name):\(n + 1) names the wall clock; a wait belongs on MonotonicTime", false,
                            code.trimmingCharacters(in: .whitespaces))
                }
            }
        }
    }
    t.check("the wall clock scan read the sources", scanned > 20, "\(scanned) files")
    t.check("every allowed use of the wall clock is still there", used.count == wallClockUses.count, "\(used.sorted())")
}
