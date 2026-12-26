// Pure logic: slots and MACs, subnets, options, bundles, locks, the entitlements file, the version.

import Darwin
import Foundation
import Virtualization

@MainActor
func testSlots(_ t: Harness) {
    var seen = Set<String>()
    for i in 0..<Slot.count {
        guard let slot = try? Slot(i) else {
            t.check("slot \(i) accepted", false)
            continue
        }
        let mac = slot.mac
        t.check("slot \(i) MAC is locally administered", mac.isLocallyAdministeredAddress, mac.string)
        t.check("slot \(i) MAC is unicast", mac.isUnicastAddress && !mac.isMulticastAddress && !mac.isBroadcastAddress, mac.string)
        t.check("slot \(i) MAC text matches the framework's", mac.string == slot.macText, "\(mac.string) vs \(slot.macText)")
        t.check("slot \(i) MAC is deterministic", (try? Slot(i))?.macText == slot.macText)
        t.check("slot \(i) octets round-trip", macOctets(mac) == slot.octets)
        seen.insert(slot.macText)
    }
    t.check("slot MACs are unique", seen.count == Slot.count, "\(seen.count) distinct of \(Slot.count)")
    t.check("slot 0 MAC", (try? Slot(0))?.macText == "02:fa:be:00:00:00")
    t.check("slot 15 MAC", (try? Slot(15))?.macText == "02:fa:be:00:00:0f")
    t.refuses("slot 16 refused", usage: true) { _ = try Slot(16) }
    t.refuses("slot -1 refused", usage: true) { _ = try Slot.parse("-1") }
    t.refuses("slot 01 refused (not canonical)", usage: true) { _ = try Slot.parse("01") }
    t.refuses("slot x refused", usage: true) { _ = try Slot.parse("x") }
}

@MainActor
func testSubnets(_ t: Harness) {
    do {
        let s = try IPv4Subnet.parse("192.168.100.0/24")
        t.check("subnet network", s.network.description == "192.168.100.0")
        t.check("gateway is the subnet's second address", s.gateway.description == "192.168.100.1")
        t.check("default reservation is the third address", s.defaultGuest.description == "192.168.100.2")
        t.check("broadcast is the last address", s.broadcast.description == "192.168.100.255")
        t.check("mask", s.maskAddress.description == "255.255.255.0")
        t.accepts("reservation inside the subnet") { try s.checkReservation(IPv4.parse("192.168.100.50")!) }
        t.refuses("reservation at the network address", usage: true) { try s.checkReservation(IPv4.parse("192.168.100.0")!) }
        t.refuses("reservation at the gateway", usage: true) { try s.checkReservation(IPv4.parse("192.168.100.1")!) }
        t.refuses("reservation at the broadcast address", usage: true) { try s.checkReservation(IPv4.parse("192.168.100.255")!) }
        t.refuses("reservation outside the subnet", usage: true) { try s.checkReservation(IPv4.parse("192.168.101.5")!) }
        let plan = try VmnetPlan(subnet: s, reservation: nil)
        t.check("plan defaults the guest to the third address", plan.guest.description == "192.168.100.2")
        let line = plan.line(slot: try Slot(3))
        for part in ["subnet=192.168.100.0/24", "gateway=192.168.100.1", "guest=192.168.100.2",
                     "mac=02:fa:be:00:00:03", "ipv6=link-local-only", "dns_proxy=off"] {
            t.check("network line has \(part)", line.contains(part), line)
        }
    } catch {
        t.check("192.168.100.0/24 parses", false, "\(error)")
    }
    for ok in ["10.20.0.0/16", "172.16.0.0/16", "172.31.255.252/30", "192.168.100.0/30", "10.0.0.0/29"] {
        t.accepts("subnet \(ok) accepted") { _ = try IPv4Subnet.parse(ok) }
    }
    if let tiny = try? IPv4Subnet.parse("192.168.100.0/30") {
        t.check("a /30 still has a guest address", tiny.defaultGuest.description == "192.168.100.2"
            && tiny.broadcast.description == "192.168.100.3")
    }
    let refused = [
        "192.168.100.1/24": "host bits",
        "8.8.8.0/24": "private",
        "100.64.0.0/16": "private",
        "172.32.0.0/16": "private",
        "169.254.0.0/16": "private",
        "10.0.0.0/8": "prefix length",
        "192.168.0.0/15": "prefix length",
        "192.168.100.0/31": "prefix length",
        "192.168.100.0/32": "prefix length",
        "192.168.100.0": "address/prefix",
        "192.168.100.0/024": "address/prefix",
        "192.168.100.0/abc": "address/prefix",
        "fd00::/64": "address/prefix",
    ]
    for (text, why) in refused.sorted(by: { $0.key < $1.key }) {
        t.refuses("subnet \(text) refused", containing: why, usage: true) { _ = try IPv4Subnet.parse(text) }
    }
    t.refuses("plan refuses a reservation at the gateway", usage: true) {
        _ = try VmnetPlan(subnet: IPv4Subnet.parse("192.168.100.0/24"), reservation: IPv4.parse("192.168.100.1"))
    }
}

@MainActor
func testOptions(_ t: Harness) {
    func options(_ args: [String], forRun: Bool = false) throws -> RunOptions {
        try RunOptions(parse(args, valued: RunOptions.valued, switches: forRun ? [] : ["--wall-only"]), forRun: forRun)
    }
    t.accepts("vmnet with a subnet") {
        let o = try options(["--slot", "2", "--subnet", "192.168.100.0/24"])
        guard o.network == .vmnet, o.vmnet?.guest.description == "192.168.100.2" else { throw Failure("wrong plan") }
    }
    t.accepts("--reserve-ip overrides the guest address") {
        let o = try options(["--slot", "2", "--subnet", "192.168.100.0/24", "--reserve-ip", "192.168.100.9"])
        guard o.vmnet?.guest.description == "192.168.100.9" else { throw Failure("wrong reservation") }
    }
    t.refuses("--slot is required", containing: "--slot", usage: true) { _ = try options(["--network", "shared-nat"]) }
    t.refuses("vmnet needs --subnet", containing: "--subnet", usage: true) { _ = try options(["--slot", "0"]) }
    t.refuses("shared-nat refuses --subnet", usage: true) {
        _ = try options(["--slot", "0", "--network", "shared-nat", "--subnet", "192.168.100.0/24"])
    }
    t.refuses("unknown network refused", usage: true) { _ = try options(["--slot", "0", "--network", "bridged"]) }
    t.refuses("--wall-only with vmnet refused", containing: "--wall-only", usage: true) {
        _ = try options(["--slot", "0", "--subnet", "192.168.100.0/24", "--wall-only"])
    }
    t.refuses("run needs --state-dir", containing: "--state-dir", usage: true) {
        _ = try options(["--slot", "0", "--network", "shared-nat"], forRun: true)
    }
    t.refuses("run has no --wall-only", usage: true) {
        _ = try options(["--slot", "0", "--network", "shared-nat", "--state-dir", "/var/empty", "--wall-only"], forRun: true)
    }
    t.refuses("a repeated option refused", usage: true) { _ = try options(["--slot", "0", "--slot", "1"]) }
    t.refuses("an unknown option refused", usage: true) { _ = try options(["--slot", "0", "--gui"]) }
    // Gone with every value it took, for both commands (rejifald/faber#158).
    for mode in ["automatic", "cached", "uncached", "fast"] {
        for forRun in [false, true] {
            let command = forRun ? "run" : "validate"
            let base = ["--slot", "0", "--network", "shared-nat"] + (forRun ? ["--state-dir", "/var/empty"] : [])
            for spelling in [["--disk-cache", mode], ["--disk-cache=\(mode)"]] {
                t.refuses("\(command) refuses \(spelling.joined(separator: " "))",
                          containing: "unknown option --disk-cache", usage: true) {
                    _ = try options(base + spelling, forRun: forRun)
                }
            }
        }
    }
    t.refuses("--console-log-max-mib needs --console-log", usage: true) {
        _ = try options(["--slot", "0", "--network", "shared-nat", "--console-log-max-mib", "8"])
    }
    t.refuses("--console-log-max-mib 0 refused", usage: true) {
        _ = try options(["--slot", "0", "--network", "shared-nat", "--console-log", "/tmp/x.log", "--console-log-max-mib", "0"])
    }
    t.accepts("--console-log-max-mib sets the cap") {
        let o = try options(["--slot", "0", "--network", "shared-nat", "--console-log", "/tmp/x.log", "--console-log-max-mib", "8"])
        guard o.consoleLogMaxMiB == 8 else { throw Failure("cap not set") }
    }
}

/// The writable disk of each guest kind is attached host-cached, and the `config` line says so
/// (rejifald/faber#158).
@MainActor
func testDiskCaching(_ t: Harness, _ scratch: Scratch) {
    func checkWritableDisk(_ kind: BundleKind, _ options: RunOptions, _ config: VZVirtualMachineConfiguration) throws {
        guard let disk = config.storageDevices.first?.attachment as? VZDiskImageStorageDeviceAttachment,
              !disk.isReadOnly, disk.cachingMode == .cached else { throw Failure("writable disk not attached cached") }
        let line = configLine(kind, options, config)
        guard line.contains(" disk_cache=cached ") else { throw Failure("config line: \(line)") }
    }
    t.accepts("a macOS guest's writable disk is cached") {
        let dir = try scratch.dir("caching-macos")
        let options = try sharedNATOptions()
        let (config, _) = try macConfiguration(
            platform: VZMacPlatformConfiguration(), disk: scratch.sparse(dir.appendingPathComponent("disk")),
            aux: scratch.write(dir.appendingPathComponent("vz-aux")), options, network: .sharedNAT, log: nil)
        try checkWritableDisk(.macOS, options, config)
    }
    t.accepts("a Linux guest's writable disk is cached") {
        let bundle = try linuxFixture(scratch, "caching-linux")
        let options = try sharedNATOptions()
        let (config, _) = try linuxConfiguration(bundle, options, network: .sharedNAT,
                                                 identity: LinuxIdentity.load(bundle, create: false), log: nil)
        try checkWritableDisk(.linux, options, config)
    }
}

@MainActor
func testBundlesAndLocks(_ t: Harness, _ scratch: Scratch) {
    testDiskCaching(t, scratch)
    do {
        let ambiguous = try scratch.dir("ambiguous")
        try scratch.sparse(ambiguous.appendingPathComponent("disk.raw"))
        try scratch.write(ambiguous.appendingPathComponent("vz-hwmodel"))
        t.refuses("a bundle with both kinds' files refused", containing: "both") { _ = try VMBundle(url: ambiguous).kind() }

        let empty = try scratch.dir("empty")
        t.refuses("a directory with neither kind's files refused") { _ = try VMBundle(url: empty).kind() }

        let macPartial = try scratch.dir("mac-partial")
        try scratch.write(macPartial.appendingPathComponent("vz-aux"))
        t.refuses("macOS files without vz-hwmodel refused", containing: "vz-hwmodel") { _ = try VMBundle(url: macPartial).kind() }

        let linuxStray = try scratch.dir("linux-stray")
        try scratch.sparse(linuxStray.appendingPathComponent("disk.raw"))
        try scratch.write(linuxStray.appendingPathComponent("vz-identifier"))
        t.refuses("a Linux bundle with a stray vz-identifier refused", containing: "both") { _ = try VMBundle(url: linuxStray).kind() }

        let linux = try scratch.dir("kind-linux")
        try scratch.sparse(linux.appendingPathComponent("disk.raw"))
        t.check("disk.raw makes a Linux bundle", (try? VMBundle(url: linux).kind()) == .linux)

        t.refuses("clone refuses a Linux bundle", containing: "Linux") {
            _ = try clone(VMBundle(url: linux), VMBundle(url: scratch.url.appendingPathComponent("never")), keepIdentifier: false)
        }
        t.check("a refused clone leaves no destination", !pathExists(scratch.url.appendingPathComponent("never")))

        // clonefile itself, on the temporary volume (APFS on every supported Mac), relative to
        // the destination directory's descriptor.
        let src = try scratch.write(scratch.url.appendingPathComponent("clone-src"), Data("faber".utf8))
        let dst = scratch.url.appendingPathComponent("clone-dst")
        let scratchFD = try openDirectory(scratch.url)
        defer { close(scratchFD) }
        t.accepts("clonefile copies a file") {
            try cloneFile(src, into: scratchFD, name: "clone-dst", displayPath: dst.path)
            guard try Data(contentsOf: dst) == Data("faber".utf8) else { throw Failure("content differs") }
        }
        t.refuses("clonefile refuses an existing destination", containing: "refusing to fall back") {
            try cloneFile(src, into: scratchFD, name: "clone-dst", displayPath: dst.path)
        }
        let dangling = scratch.url.appendingPathComponent("clone-dangling")
        try FileManager.default.createSymbolicLink(at: dangling, withDestinationURL: scratch.url.appendingPathComponent("clone-nowhere"))
        t.refuses("clonefile refuses a symlink at the destination", containing: "refusing to fall back") {
            try cloneFile(src, into: scratchFD, name: "clone-dangling", displayPath: dangling.path)
        }
        t.check("... and does not write through it", !pathExists(scratch.url.appendingPathComponent("clone-nowhere")))

        // A golden image in the store is read-only (root:wheel 444); its per-job clone must be
        // writable by this account, or Virtualization cannot open the disk and aux storage.
        let golden = try scratch.write(scratch.url.appendingPathComponent("golden-aux"), Data("aux".utf8))
        _ = chmod(golden.path, 0o444)
        let jobCopy = scratch.url.appendingPathComponent("job-aux")
        t.accepts("a clone of a read-only file is this account's to write") {
            try cloneWritable(golden, into: scratchFD, name: "job-aux", displayPath: jobCopy.path)
            var st = stat()
            guard lstat(jobCopy.path, &st) == 0 else { throw Failure("no clone") }
            guard st.st_mode & 0o777 == 0o600, st.st_uid == geteuid() else {
                throw Failure("mode \(String(st.st_mode & 0o777, radix: 8)) uid \(st.st_uid)")
            }
            guard access(jobCopy.path, W_OK) == 0 else { throw Failure("not writable") }
        }
        var goldenSt = stat()
        t.check("the source stays read-only", lstat(golden.path, &goldenSt) == 0 && goldenSt.st_mode & 0o777 == 0o444)
        t.refuses("cloneWritable refuses an existing destination", containing: "refusing to fall back") {
            try cloneWritable(golden, into: scratchFD, name: "job-aux", displayPath: jobCopy.path)
        }

        testCloneWrites(t, scratch, golden: golden)

        // Bundle files must be regular files, never symlinks.
        let linked = try scratch.dir("linked")
        let outside = try scratch.sparse(scratch.url.appendingPathComponent("outside.raw"))
        try FileManager.default.createSymbolicLink(at: linked.appendingPathComponent("disk.raw"), withDestinationURL: outside)
        t.refuses("a symlinked disk refused", containing: "not a regular file") {
            _ = try regularFile(VMBundle(url: linked).rawDisk)
        }

        // Locks: a second holder is refused, even inside one process (flock is per open file).
        let state = try scratch.dir("state")
        chmod(state.path, 0o700)
        let slot = try Slot(4)
        let first = try slot.lock(stateDir: state)
        t.refuses("a held slot refused", containing: "slot 4 is in use") { _ = try slot.lock(stateDir: state) }
        t.accepts("another slot is free") { close(try Slot(5).lock(stateDir: state).fd) }
        close(first.fd)
        t.accepts("a released slot can be taken again") { close(try slot.lock(stateDir: state).fd) }
        let firstBundle = try VMBundle(url: linux).lock()
        t.refuses("a running bundle refused", containing: "already running") { _ = try VMBundle(url: linux).lock() }
        close(firstBundle.fd)
        let fakeState = scratch.url.appendingPathComponent("state-link")
        try FileManager.default.createSymbolicLink(at: fakeState, withDestinationURL: state)
        t.refuses("a symlinked state dir refused") { _ = try slot.lock(stateDir: fakeState) }
        try FileManager.default.createSymbolicLink(at: state.appendingPathComponent("slot-6.lock"), withDestinationURL: outside)
        t.refuses("a symlinked slot lock refused") { _ = try Slot(6).lock(stateDir: state) }

        // The console log is opened without following a symlink.
        let logLink = scratch.url.appendingPathComponent("log-link")
        try FileManager.default.createSymbolicLink(at: logLink, withDestinationURL: outside)
        t.refuses("a symlinked console log refused", containing: "symlink") { _ = try ConsoleLog.open(logLink, create: true) }
        let absentLog = scratch.url.appendingPathComponent("absent.log")
        t.accepts("validate's console log never creates the file") {
            let log = try ConsoleLog.open(absentLog, create: false)
            defer { log.removeScratch() }
            guard !pathExists(absentLog), log.scratch != nil else { throw Failure("validate created \(absentLog.path)") }
        }
    } catch {
        t.check("bundle fixtures", false, "\(error)")
    }
}

/// clone's writes and the check on the directory it writes into (#14). A real
/// VZMacHardwareModel cannot be made on a CI runner, so the write step gets its bytes passed in;
/// clone itself keeps loadHardwareModel as its precondition. `golden` is a read-only (0444) file.
@MainActor
private func testCloneWrites(_ t: Harness, _ scratch: Scratch, golden: URL) {
    func names(_ url: URL) -> [String] { ((try? FileManager.default.contentsOfDirectory(atPath: url.path)) ?? []).sorted() }
    func mode(_ url: URL) -> mode_t? {
        var st = stat()
        return lstat(url.path, &st) == 0 ? st.st_mode : nil
    }
    do {
        let root = try scratch.dir("clone-writes")
        chmod(root.path, 0o700)
        let srcDisk = try scratch.write(root.appendingPathComponent("src-disk"), Data("disk".utf8))
        let hardwareModel = Data("hardware model".utf8)
        let identifier = Data("identifier".utf8)

        // A clone that succeeds.
        let made = VMBundle(url: root.appendingPathComponent("made"))
        t.accepts("a clone is written") {
            try writeClone(made, disk: srcDisk, aux: golden, hardwareModel: hardwareModel, identifier: identifier)
        }
        var st = stat()
        t.check("a clone's directory is this account's and 0700", lstat(made.url.path, &st) == 0
            && st.st_mode & S_IFMT == S_IFDIR && st.st_mode & 0o7777 == 0o700 && st.st_uid == geteuid())
        t.check("a clone holds the marker, disk, vz-aux, vz-hwmodel and vz-identifier and nothing else",
                names(made.url) == ["disk", cloneMarkerName, "vz-aux", "vz-hwmodel", "vz-identifier"].sorted(),
                names(made.url).joined(separator: ","))
        t.check("a clone carries faber's marker", made.isMarkedClone)
        t.check("the clone's disk is the source's", (try? Data(contentsOf: made.disk)) == Data("disk".utf8))
        t.check("the clone's vz-aux is the source's", (try? Data(contentsOf: made.aux)) == Data("aux".utf8))
        for file in [made.disk, made.aux] {
            t.check("the clone's \(file.lastPathComponent) is a regular file, this account's, 0600",
                    lstat(file.path, &st) == 0 && st.st_mode & S_IFMT == S_IFREG && st.st_mode & 0o7777 == 0o600
                        && st.st_uid == geteuid())
        }
        t.check("the clone's vz-hwmodel holds the bytes given", (try? Data(contentsOf: made.hardwareModelFile)) == hardwareModel)
        t.check("the clone's vz-identifier holds the bytes given", (try? Data(contentsOf: made.identifierFile)) == identifier)
        t.check("the source's aux stays read-only", mode(golden).map { $0 & 0o777 } == 0o444)

        // An existing destination is refused and left as it was, a symlink included.
        let existing = try scratch.dir("clone-writes/existing")
        try scratch.write(existing.appendingPathComponent("keep"), Data("keep".utf8))
        t.refuses("a clone into an existing directory is refused", containing: "already exists") {
            try writeClone(VMBundle(url: existing), disk: srcDisk, aux: golden, hardwareModel: hardwareModel, identifier: identifier)
        }
        t.check("... and the directory is left as it was", names(existing) == ["keep"])
        let linkDst = root.appendingPathComponent("link-dst")
        try FileManager.default.createSymbolicLink(at: linkDst, withDestinationURL: existing)
        t.refuses("a clone onto a symlink is refused", containing: "already exists") {
            try writeClone(VMBundle(url: linkDst), disk: srcDisk, aux: golden, hardwareModel: hardwareModel, identifier: identifier)
        }
        t.check("... and the link and its target are left as they were",
                mode(linkDst).map { $0 & S_IFMT } == S_IFLNK && names(existing) == ["keep"])

        // The marker is written first; a later write that fails takes it and the directory away.
        let cut = VMBundle(url: root.appendingPathComponent("cut"))
        var order: [String] = []
        var thereAtDisk: [String] = []
        t.refuses("a clone whose later write fails is refused", containing: "cut short") {
            try writeClone(cut, disk: srcDisk, aux: golden, hardwareModel: hardwareModel, identifier: identifier) { file in
                order.append(file)
                guard file == "disk" else { return }
                thereAtDisk = names(cut.url)
                throw Failure("cut short")
            }
        }
        t.check("the marker is the first file written", order == [cloneMarkerName, "disk"], order.joined(separator: ","))
        t.check("... and the only one there when the disk is cloned", thereAtDisk == [cloneMarkerName],
                thereAtDisk.joined(separator: ","))
        t.check("a clone cut short leaves no directory", !pathExists(cut.url))

        let noAux = VMBundle(url: root.appendingPathComponent("no-aux"))
        t.refuses("a clone whose vz-aux cannot be cloned is refused", containing: "refusing to fall back") {
            try writeClone(noAux, disk: srcDisk, aux: root.appendingPathComponent("absent-aux"),
                           hardwareModel: hardwareModel, identifier: identifier)
        }
        t.check("... and leaves no directory", !pathExists(noAux.url))
        t.check("... and the source disk is untouched", (try? Data(contentsOf: srcDisk)) == Data("disk".utf8))

        // The check on the directory written into, on its own, so a swap needs no race: what is
        // refused is neither written into nor removed.
        let rootFD = try openDirectory(root)
        defer { close(rootFD) }
        let target = try scratch.dir("clone-writes/target")
        chmod(target.path, 0o700)
        try scratch.write(target.appendingPathComponent("sentinel"))
        let swapped = root.appendingPathComponent("swapped-link")
        try FileManager.default.createSymbolicLink(at: swapped, withDestinationURL: target)
        t.refuses("a symlink in the new bundle's place is refused", containing: "symlink") {
            _ = try openNewBundleDirectory(in: rootFD, name: "swapped-link", displayPath: swapped.path)
        }
        t.check("... and it and its target are left as they were",
                mode(swapped).map { $0 & S_IFMT } == S_IFLNK && names(target) == ["sentinel"])
        let open = try scratch.dir("clone-writes/open")
        chmod(open.path, 0o755)
        try scratch.write(open.appendingPathComponent("sentinel"))
        t.refuses("a new bundle directory with mode 755 is refused", containing: "expected 700") {
            _ = try openNewBundleDirectory(in: rootFD, name: "open", displayPath: open.path)
        }
        t.check("... and left as it was", names(open) == ["sentinel"] && mode(open).map { $0 & 0o7777 } == 0o755)
        t.accepts("a new bundle directory of this account's, 0700, is accepted") {
            close(try openNewBundleDirectory(in: rootFD, name: "target", displayPath: target.path))
        }
        var other = stat()
        other.st_mode = S_IFDIR | 0o700
        other.st_uid = geteuid() &+ 1
        t.refuses("a new bundle directory with another owner is refused", containing: "owned by uid") {
            try checkNewBundleDirectory(other, euid: geteuid(), path: "/b")
        }
        other.st_uid = geteuid()
        other.st_mode = S_IFLNK | 0o700
        t.refuses("a symlink is not a new bundle directory", containing: "not a directory") {
            try checkNewBundleDirectory(other, euid: geteuid(), path: "/b")
        }
        other.st_mode = S_IFDIR | 0o1700
        t.refuses("a new bundle directory with extra mode bits is refused", containing: "expected 700") {
            try checkNewBundleDirectory(other, euid: geteuid(), path: "/b")
        }

        // The identifier a clone gets: the source's when kept, else a fresh one.
        let idSource = VMBundle(url: try scratch.dir("clone-writes/id-source"))
        let original = VZMacMachineIdentifier().dataRepresentation
        try scratch.write(idSource.identifierFile, original)
        t.check("keepIdentifier keeps the source's identifier", (try? cloneIdentifier(idSource, keep: true)) == original)
        let fresh = try cloneIdentifier(idSource, keep: false)
        t.check("a clone gets a fresh identifier otherwise",
                fresh != original && VZMacMachineIdentifier(dataRepresentation: fresh) != nil)
    } catch {
        t.check("clone write fixtures", false, "\(error)")
    }
}

@MainActor
func testEntitlementsFile(_ t: Harness, path: String?) {
    guard let path else {
        t.skip("entitlements file", "no path given (test.sh passes launcher/faber-vm.entitlements)")
        return
    }
    guard let data = FileManager.default.contents(atPath: path), let dict = plist(data) else {
        t.check("entitlements file is a plist dictionary", false, path)
        return
    }
    t.check("entitlements hold exactly one key", dict.keys.sorted() == ["com.apple.security.virtualization"],
            dict.keys.sorted().joined(separator: ","))
    t.check("the virtualization entitlement is true", (dict["com.apple.security.virtualization"] as? Bool) == true)
    t.check("no bridged-networking entitlement", dict["com.apple.vm.networking"] == nil)
}

@MainActor
func testVersion(_ t: Harness) {
    let pattern = #"^[0-9]+\.[0-9]+\.[0-9]+([-+][0-9A-Za-z.+-]+)?$"#
    t.check("the stamped version is a semver with optional build metadata",
            faberVMVersion.range(of: pattern, options: .regularExpression) != nil, faberVMVersion)
}

@MainActor
func testLogTimestamps(_ t: Harness) {
    t.check("epoch", logTimestamp(Date(timeIntervalSince1970: 0)) == "1970-01-01T00:00:00.000Z")
    t.check("milliseconds and UTC", logTimestamp(Date(timeIntervalSince1970: 1_796_201_802.752)) == "2026-12-02T08:56:42.752Z",
            logTimestamp(Date(timeIntervalSince1970: 1_796_201_802.752)))
    t.check("a leap day", logTimestamp(Date(timeIntervalSince1970: 1_709_164_799.999)) == "2024-02-28T23:59:59.999Z")
    let at = Date(timeIntervalSince1970: 1_796_201_802.752)
    t.check("a stamped line is the timestamp, one space, the line unchanged",
            stamped("faber-vm: slot 0: stopped reason=requested", on: true, at: at)
                == "2026-12-02T08:56:42.752Z faber-vm: slot 0: stopped reason=requested")
    t.check("a line is untouched when stamping is off", stamped("protocol=2", on: false, at: at) == "protocol=2")
}
