// A bundle is a directory holding one VM. Its kind is read from the files in it, never from
// its name:
//   macOS (Lima's layout): disk, vz-aux, vz-hwmodel, vz-identifier
//   Linux: disk.raw (RAW), efi-vars and machine-id (both created by the first run), and
//          seed.iso, a cloud-init seed attached read-only while it exists
// The launcher adds faber-vm.lock to a bundle it runs, and faber-clone to a clone it makes.
// Every one of these must be a regular file: a symlink is refused, so a bundle cannot point
// the launcher at a disk that lives somewhere else.

import Darwin
import Foundation
import Virtualization

enum BundleKind: String {
    case macOS = "macos"
    case linux
}

/// The marker `clone` writes, so a sweep can remove the clones faber made and nothing else
/// (AGENTS.md: read labels, never names).
let cloneMarkerName = "faber-clone"
let cloneMarkerContents = "org.faber.kind=vm-clone\n"

struct VMBundle {
    let url: URL

    init(_ path: String) { url = absoluteURL(path) }
    init(url: URL) { self.url = url.standardizedFileURL }
    /// A path realpath(3) already resolved: kept as is, since standardizing would put the
    /// /var and /tmp symlinks back.
    private init(resolved: URL) { url = resolved }

    /// The bundle validate and run use: its path resolved, and it and the directory holding it
    /// changeable by this account alone, so no other account can swap a file between the wall
    /// check and the framework opening it by path. Every directory above them up to / must be
    /// this account's or root's, without group or other write unless sticky. A golden image
    /// is root's and is only ever read by clone, which does not ask this.
    static func forRun(_ path: String) throws -> VMBundle {
        let url = try resolvedURL(absoluteURL(path))
        try requirePrivateDirectory(url)
        try requirePrivateDirectory(url.deletingLastPathComponent())
        try requireSafeAncestors(above: url.deletingLastPathComponent())
        return VMBundle(resolved: url)
    }

    // macOS
    var disk: URL { file("disk") }
    var aux: URL { file("vz-aux") }
    var hardwareModelFile: URL { file("vz-hwmodel") }
    var identifierFile: URL { file("vz-identifier") }

    // Linux
    var rawDisk: URL { file("disk.raw") }
    var variableStoreFile: URL { file("efi-vars") }
    var machineIDFile: URL { file("machine-id") }
    var seed: URL { file("seed.iso") }

    // Both
    var lockName: String { "faber-vm.lock" }
    var marker: URL { file(cloneMarkerName) }

    func file(_ name: String) -> URL { url.appendingPathComponent(name) }

    /// vz-hwmodel marks a macOS bundle and disk.raw a Linux one. Both, or neither, is refused:
    /// a bundle carrying any file of the other kind is ambiguous.
    func kind() throws -> BundleKind {
        let mac = [hardwareModelFile, aux, identifierFile].contains(where: pathExists)
        let linux = [rawDisk, variableStoreFile, machineIDFile, seed].contains(where: pathExists)
        switch (mac, linux) {
        case (true, false):
            guard pathExists(hardwareModelFile) else {
                throw Failure("\(url.path) has macOS bundle files but no vz-hwmodel")
            }
            return .macOS
        case (false, true):
            guard pathExists(rawDisk) else { throw Failure("\(url.path) has Linux bundle files but no disk.raw") }
            return .linux
        case (true, true):
            throw Failure("\(url.path) has both macOS (vz-*) and Linux (disk.raw, efi-vars, machine-id, seed.iso) files; refusing to guess its kind")
        case (false, false):
            throw Failure("\(url.path) is not a bundle: it has neither vz-hwmodel (macOS) nor disk.raw (Linux)")
        }
    }

    var isMarkedClone: Bool {
        guard (try? regularFile(marker)) != nil,
              let text = try? String(contentsOf: marker, encoding: .utf8) else { return false }
        return text == cloneMarkerContents
    }

    func loadHardwareModel() throws -> VZMacHardwareModel {
        _ = try regularFile(hardwareModelFile)
        let data = try Data(contentsOf: hardwareModelFile)
        guard let model = VZMacHardwareModel(dataRepresentation: data) else {
            throw Failure("\(hardwareModelFile.path): not a VZMacHardwareModel data representation")
        }
        return model
    }

    func loadIdentifier() throws -> VZMacMachineIdentifier {
        _ = try regularFile(identifierFile)
        let data = try Data(contentsOf: identifierFile)
        guard let identifier = VZMacMachineIdentifier(dataRepresentation: data) else {
            throw Failure("\(identifierFile.path): not a VZMacMachineIdentifier data representation")
        }
        return identifier
    }

    /// Hold the bundle's lock for the life of the process, so one bundle never boots twice.
    func lock() throws -> HeldLock {
        let dir = try openDirectory(url)
        defer { close(dir) }
        return try HeldLock.acquire(
            in: dir, name: lockName, displayPath: file(lockName).path,
            busy: "\(url.path) is already running under another faber-vm (\(lockName) is locked)")
    }
}

// MARK: - Linux identity

/// The machine identifier and EFI variable store of a Linux bundle. `run` creates both files
/// on the first boot and loads them afterwards; a malformed one is an error, never replaced.
/// `validate` writes nothing into the bundle: without machine-id it uses a throwaway
/// identifier, and without efi-vars a throwaway store in a temporary directory it removes.
struct LinuxIdentity {
    let machineIdentifier: VZGenericMachineIdentifier
    let variableStore: VZEFIVariableStore
    /// The file the store lives in, which the wall checks by identity.
    let variableStoreFile: URL
    let created: [String]
    let scratch: URL?

    static func load(_ bundle: VMBundle, create: Bool) throws -> LinuxIdentity {
        var created: [String] = []

        let identifier: VZGenericMachineIdentifier
        if pathExists(bundle.machineIDFile) {
            _ = try regularFile(bundle.machineIDFile)
            let data = try Data(contentsOf: bundle.machineIDFile)
            guard let loaded = VZGenericMachineIdentifier(dataRepresentation: data) else {
                throw Failure("\(bundle.machineIDFile.path): not a VZGenericMachineIdentifier data representation")
            }
            identifier = loaded
        } else {
            identifier = VZGenericMachineIdentifier()
            if create {
                // .withoutOverwriting is O_EXCL: it refuses a file, or a symlink, put there since.
                try identifier.dataRepresentation.write(to: bundle.machineIDFile, options: .withoutOverwriting)
                created.append(bundle.machineIDFile.lastPathComponent)
            }
        }

        if pathExists(bundle.variableStoreFile) {
            _ = try regularFile(bundle.variableStoreFile)
            return LinuxIdentity(machineIdentifier: identifier,
                                 variableStore: VZEFIVariableStore(url: bundle.variableStoreFile),
                                 variableStoreFile: bundle.variableStoreFile, created: created, scratch: nil)
        }
        if create {
            let store = try VZEFIVariableStore(creatingVariableStoreAt: bundle.variableStoreFile)
            created.append(bundle.variableStoreFile.lastPathComponent)
            return LinuxIdentity(machineIdentifier: identifier, variableStore: store,
                                 variableStoreFile: bundle.variableStoreFile, created: created, scratch: nil)
        }
        let scratch = FileManager.default.temporaryDirectory
            .appendingPathComponent("faber-vm-validate-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: scratch, withIntermediateDirectories: false,
                                                attributes: [.posixPermissions: 0o700])
        do {
            let file = scratch.appendingPathComponent("efi-vars")
            let store = try VZEFIVariableStore(creatingVariableStoreAt: file)
            return LinuxIdentity(machineIdentifier: identifier, variableStore: store,
                                 variableStoreFile: file, created: created, scratch: scratch)
        } catch {
            try? FileManager.default.removeItem(at: scratch)
            throw error
        }
    }

    /// validate only: remove the throwaway store's directory.
    func removeScratch() {
        if let scratch { try? FileManager.default.removeItem(at: scratch) }
    }
}

// MARK: - clone

/// A bundle directory being made: the directory holding it opened once, the bundle made 0700
/// in it, then opened once more and held to `openNewBundleDirectory`. Every file goes into it
/// through `fd` (openat, clonefileat, fchmodat), never by path, so a directory swapped in at the
/// path after it was made is refused, not written into (#14). `discard` removes only what was
/// made here, and the directory itself only while it is still the one opened.
final class NewBundleDirectory {
    let url: URL
    /// The bundle directory, checked.
    let fd: Int32
    private let parentFD: Int32
    private let name: String
    /// The files made in it, in order, for discard.
    private(set) var made: [String] = []

    private init(url: URL, fd: Int32, parentFD: Int32, name: String) {
        self.url = url
        self.fd = fd
        self.parentFD = parentFD
        self.name = name
    }

    deinit {
        close(fd)
        close(parentFD)
    }

    /// Make `url` as a new directory, 0700, refusing one that exists. A directory that fails
    /// the check after it is made is left where it is, with nothing written into it.
    static func make(_ url: URL) throws -> NewBundleDirectory {
        let name = url.lastPathComponent
        let parentFD = try openDirectory(url.deletingLastPathComponent())
        guard mkdirat(parentFD, name, 0o700) == 0 else {
            let code = errno
            close(parentFD)
            if code == EEXIST { throw Failure("\(url.path) already exists; refusing to overwrite") }
            throw Failure("\(url.path): mkdir: \(errnoText(code))")
        }
        // mkdir's mode is masked by the umask; set it exactly, never following a symlink. Its
        // result is not trusted: the check on the open descriptor decides.
        _ = fchmodat(parentFD, name, 0o700, AT_SYMLINK_NOFOLLOW)
        let fd: Int32
        do {
            fd = try openNewBundleDirectory(in: parentFD, name: name, displayPath: url.path)
        } catch {
            close(parentFD)
            throw error
        }
        return NewBundleDirectory(url: url, fd: fd, parentFD: parentFD, name: name)
    }

    func path(_ file: String) -> String { url.appendingPathComponent(file).path }

    /// A new file `file` holding `data`: O_EXCL and O_NOFOLLOW, so nothing there is replaced.
    func write(_ file: String, _ data: Data) throws {
        let out = openat(fd, file, O_CREAT | O_EXCL | O_NOFOLLOW | O_WRONLY | O_CLOEXEC, 0o600)
        guard out >= 0 else { throw Failure("\(path(file)): \(errnoText(errno))") }
        made.append(file)
        defer { close(out) }
        do {
            try writeAll(out, [UInt8](data))
        } catch {
            throw Failure("\(path(file)): \(error)")
        }
    }

    /// `src` cloned in as `file` and made this account's to write (see cloneWritable).
    func cloneWritable(_ src: URL, as file: String, flags: Int32 = CLONE_NOFOLLOW) throws {
        try cloneFile(src, into: fd, name: file, displayPath: path(file), flags: flags)
        made.append(file)
        try chmodOwnedFile(in: fd, name: file, mode: 0o600, displayPath: path(file))
    }

    /// Remove the files made here, then the directory, if the path still names the directory
    /// opened (same device and inode). Anything else found there is left alone.
    func discard() {
        for file in made.reversed() { unlinkat(fd, file, 0) }
        made = []
        var opened = stat()
        var here = stat()
        guard fstat(fd, &opened) == 0, fstatat(parentFD, name, &here, AT_SYMLINK_NOFOLLOW) == 0,
              here.st_mode & S_IFMT == S_IFDIR, here.st_dev == opened.st_dev, here.st_ino == opened.st_ino
        else { return }
        unlinkat(parentFD, name, AT_REMOVEDIR)
    }
}

/// A bundle directory just made, as `openNewBundleDirectory` holds it: a real directory, this
/// account's, mode exactly 0700. Pure, so a test can hand it another owner.
func checkNewBundleDirectory(_ st: stat, euid: uid_t, path: String) throws {
    guard st.st_mode & S_IFMT == S_IFDIR else {
        throw Failure("\(path): not a directory (a symlink is refused); refusing to write into it")
    }
    guard st.st_uid == euid else {
        throw Failure("\(path): owned by uid \(st.st_uid), not by this process's uid \(euid); refusing to write into it")
    }
    guard st.st_mode & 0o7777 == 0o700 else {
        throw Failure("\(path): mode \(String(st.st_mode & 0o7777, radix: 8)), expected 700; refusing to write into it")
    }
}

/// Open `name` in the directory `parentFD` without following a symlink, and hold what was
/// opened to checkNewBundleDirectory by fstat on that descriptor: the directory checked is the
/// one written into. Writes and removes nothing.
func openNewBundleDirectory(in parentFD: Int32, name: String, displayPath: String) throws -> Int32 {
    let fd = openat(parentFD, name, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)
    guard fd >= 0 else {
        throw Failure("\(displayPath): not a directory (a symlink is refused): \(errnoText(errno)); refusing to write into it")
    }
    var st = stat()
    guard fstat(fd, &st) == 0 else {
        let code = errno
        close(fd)
        throw Failure("\(displayPath): fstat: \(errnoText(code))")
    }
    do {
        try checkNewBundleDirectory(st, euid: geteuid(), path: displayPath)
    } catch {
        close(fd)
        throw error
    }
    return fd
}

/// clonefileat(2) `src` to `name` inside the directory `dirFD`. CLONE_NOFOLLOW clones a
/// symlinked source as the link, never its target, and an existing `name`, a symlink
/// included, is refused. Never a full copy.
func cloneFile(_ src: URL, into dirFD: Int32, name: String, displayPath: String, flags: Int32 = CLONE_NOFOLLOW) throws {
    guard clonefileat(AT_FDCWD, src.path, dirFD, name, UInt32(flags)) == 0 else {
        let code = errno
        let why: String
        switch code {
        case EXDEV: why = "source and destination are on different volumes; clones cannot cross volumes"
        case ENOTSUP: why = "the filesystem does not support clones (APFS needed)"
        default: why = String(cString: strerror(code))
        }
        throw Failure("clonefile \(src.path) -> \(displayPath): \(why) (errno \(code)); refusing to fall back to a full copy")
    }
}

/// Set the mode of `name` in `dirFD`, never following a symlink, once fstatat holds it to
/// checkOwnedFile: a regular file this account owns, with one link. Not through an open of the
/// file, which a clone of a source with no read bit would refuse. `dirFD` is a directory only
/// this account can change (openNewBundleDirectory), so nothing is swapped between the two.
func chmodOwnedFile(in dirFD: Int32, name: String, mode: mode_t, displayPath: String) throws {
    var st = stat()
    guard fstatat(dirFD, name, &st, AT_SYMLINK_NOFOLLOW) == 0 else {
        throw Failure("\(displayPath): fstatat: \(errnoText(errno))")
    }
    try checkOwnedFile(st, euid: geteuid(), path: displayPath)
    guard fchmodat(dirFD, name, mode, AT_SYMLINK_NOFOLLOW) == 0 else {
        throw Failure("chmod \(String(mode, radix: 8)) \(displayPath): \(errnoText(errno))")
    }
}

/// clonefileat(2) `src` to `name` in `dirFD`, then make the copy this account's to write
/// (0600). clonefile keeps the source's mode, and the image store's golden images are read-only
/// (root:wheel 444, ADR-0049), so a clone of one would be 0444 too: Virtualization opens the
/// disk and the auxiliary storage read-write, and refused every job VM with "Failed to open
/// auxiliary storage ... Permission denied" (October 2026, #76). The clone is in a directory
/// only this account enters, so the mode is the only thing to change.
func cloneWritable(_ src: URL, into dirFD: Int32, name: String, displayPath: String) throws {
    try cloneFile(src, into: dirFD, name: name, displayPath: displayPath)
    try chmodOwnedFile(in: dirFD, name: name, mode: 0o600, displayPath: displayPath)
}

/// The machine identifier a clone gets: the source's when `keep`, else a fresh one.
func cloneIdentifier(_ src: VMBundle, keep: Bool) throws -> Data {
    keep ? try src.loadIdentifier().dataRepresentation : VZMacMachineIdentifier().dataRepresentation
}

/// clone's writes, once the source is checked: `dst` made by NewBundleDirectory, then the
/// marker, `disk` and `aux` cloned (0600), the hardware model and the identifier, each through
/// the directory's descriptor. The marker goes first, so even a clone left half-made by a
/// crash is one the sweep removes; on a failure everything made here is removed.
/// `beforeEach` is called with each file's name before it is written: a test fails one there.
func writeClone(_ dst: VMBundle, disk: URL, aux: URL, hardwareModel: Data, identifier: Data,
                beforeEach: (String) throws -> Void = { _ in }) throws {
    let dir = try NewBundleDirectory.make(dst.url)
    var finished = false
    defer { if !finished { dir.discard() } }

    try beforeEach(cloneMarkerName)
    try dir.write(cloneMarkerName, Data(cloneMarkerContents.utf8))
    for (src, file) in [(disk, dst.disk.lastPathComponent), (aux, dst.aux.lastPathComponent)] {
        try beforeEach(file)
        try dir.cloneWritable(src, as: file)
    }
    try beforeEach(dst.hardwareModelFile.lastPathComponent)
    try dir.write(dst.hardwareModelFile.lastPathComponent, hardwareModel)
    try beforeEach(dst.identifierFile.lastPathComponent)
    try dir.write(dst.identifierFile.lastPathComponent, identifier)
    finished = true
}

/// A per-job copy of a macOS bundle: clonefile(2) for the disk and auxiliary storage, never a
/// full copy; the hardware model copied; a fresh machine identifier unless `keepIdentifier`;
/// and faber's marker. The Linux VM is one long-lived bundle per host and is never cloned per
/// job: the supervisor makes it once (prepareLinuxBundle).
func clone(_ src: VMBundle, _ dst: VMBundle, keepIdentifier: Bool) throws -> [String] {
    guard try src.kind() == .macOS else {
        throw Failure("clone: \(src.url.path) is a Linux bundle; clone makes per-job copies of macOS bundles only")
    }
    _ = try regularFile(src.disk)
    _ = try regularFile(src.aux)
    _ = try src.loadHardwareModel()  // refuse to clone a bundle that would never boot
    let identifier = try cloneIdentifier(src, keep: keepIdentifier)
    guard src.url != dst.url else { throw Failure("clone: source and destination are the same bundle") }
    guard !pathExists(dst.url) else { throw Failure("clone: \(dst.url.path) already exists; refusing to overwrite") }

    try writeClone(dst, disk: src.disk, aux: src.aux, hardwareModel: try Data(contentsOf: src.hardwareModelFile),
                   identifier: identifier)

    var lines = ["cloned src=\(src.url.path) dst=\(dst.url.path) identifier=\(keepIdentifier ? "kept" : "new")",
                 "marker=\(cloneMarkerName) kind=vm-clone"]
    if keepIdentifier {
        lines.append("note=same-identifier-as-source")
    }
    return lines
}
