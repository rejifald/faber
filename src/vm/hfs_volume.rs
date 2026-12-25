//! A raw, read-only-by-use HFS+ disk image of a folder, made with `hdiutil`
//! without ever mounting it where another account can see it.
//!
//! Two disks are built this way: the runner's tools disk ([`super::tools_disk`],
//! volume `FABERTOOLS`) and the golden build's setup disk (ADR-0049). The guest
//! finds each by its volume label, mounts it with owners honoured, and needs an
//! HFS+ filesystem on a GPT disk.
//!
//! **Why not `hdiutil create -srcfolder`.** That one command builds the image by
//! mounting a scratch copy at `/Volumes/<volume name>`, copying the folder in and
//! unmounting it. `/Volumes` is the one place every account and every file
//! watcher on the Mac looks: a process outside faber that opens a file there
//! (a VM's shared-folder service, an indexer, an antivirus) holds the volume
//! busy, the unmount fails (`hdiutil: create failed - Resource busy`) and
//! `hdiutil` exits 1. Nothing faber does afterwards can win that race, and with
//! `-quiet` it said nothing about it. So faber now runs the steps itself:
//!
//! 1. `hdiutil create -size … -fs HFS+ -layout GPTSPUD` makes a blank raw image
//!    (`diskimage-class=CRawDiskImage`: plain blocks, no UDIF trailer, which is
//!    what Virtualization.framework attaches and what `-format UDTO` wrote before);
//! 2. `hdiutil attach -nobrowse -owners on -mountpoint <dir>` mounts it on a
//!    directory beside `out`, inside the caller's private (0700) staging
//!    directory, where no other account can open anything;
//! 3. `ditto` copies the folder in, and the volume's root takes the folder's mode;
//! 4. `hdiutil detach`, retried, then forced: the mount is faber's alone;
//! 5. the image is renamed onto `out`.
//!
//! Every tool's stderr is captured, made safe to print, and carried in the error,
//! in the C locale, so a failure says why in the log.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use tokio::process::Command;

/// `hdiutil`, by absolute path: the daemon's `PATH` is not trusted for it.
const HDIUTIL: &str = "/usr/bin/hdiutil";
/// `ditto`, by absolute path.
const DITTO: &str = "/usr/bin/ditto";
/// How much of one stream of one tool is read. `hdiutil` and `ditto` print a
/// few lines; this is for a tool gone wrong, not a limit anything reaches.
const OUTPUT_CAP: usize = 1024 * 1024;
/// How much of a failed tool's output an error carries.
const ERROR_TEXT_MAX: usize = 2000;
/// HFS+ allocates in 4 KiB blocks by default at these sizes.
const BLOCK: u64 = 4096;
/// Fixed room for the filesystem's own structures (volume header, catalog and
/// extents B-trees, allocation bitmap) beyond the per-entry estimate.
const FS_OVERHEAD: u64 = 16 * 1024 * 1024;
/// How many plain `detach` attempts precede `detach -force`.
const DETACH_ATTEMPTS: u32 = 3;

/// A raw HFS+ image of `src_dir`'s contents at exactly `out`, its volume named
/// `volname`. `out`'s directory should be private to the caller: the scratch image
/// and the mount point are made beside `out` (see the module docs). Each child
/// is killed if this future is dropped, and a volume still mounted then is
/// force-detached.
pub async fn build_volume(src_dir: &Path, out: &Path, volname: &str) -> anyhow::Result<()> {
    let work = Work::beside(out);
    work.clear().await;
    let result = build_into(src_dir, &work, volname).await;
    if result.is_ok() {
        tokio::fs::rename(&work.image, out).await?;
    }
    work.clear().await;
    result
}

/// The scratch paths for building `out`: siblings, so the rename onto `out` stays
/// on one filesystem and inside the caller's private directory.
struct Work {
    image: PathBuf,
    mount: PathBuf,
}

impl Work {
    fn beside(out: &Path) -> Self {
        // Appended, never `with_extension`: the names carry dots
        // (`runner-2.330.0-agent-0.4.0-…`). `.dmg` because `hdiutil create`
        // appends it to a name without it.
        let with = |suffix: &str| {
            let mut p = out.as_os_str().to_owned();
            p.push(suffix);
            PathBuf::from(p)
        };
        Self {
            image: with(".building.dmg"),
            mount: with(".mnt"),
        }
    }

    /// Remove what an earlier, interrupted build left. Best-effort: the build
    /// that follows fails loudly on whatever this could not remove.
    async fn clear(&self) {
        let _ = tokio::fs::remove_file(&self.image).await;
        let _ = tokio::fs::remove_dir(&self.mount).await;
    }
}

async fn build_into(src_dir: &Path, work: &Work, volname: &str) -> anyhow::Result<()> {
    let src = src_dir.to_path_buf();
    let size_mib = tokio::task::spawn_blocking(move || volume_size_mib(&src)).await??;
    let src_mode = std::fs::metadata(src_dir)?.permissions().mode() & 0o7777;

    run(
        hdiutil(create_args(volname, size_mib, &work.image)),
        "hdiutil create",
    )
    .await?;

    // 0700 from the first instant, and fresh: a directory someone else made is
    // never mounted on.
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(&work.mount)?;
    }
    run(
        hdiutil(attach_args(&work.image, &work.mount)),
        "hdiutil attach",
    )
    .await?;
    let mounted = Mounted::new(work.mount.clone());

    let mut ditto = Command::new(DITTO);
    ditto.arg(src_dir).arg(&work.mount);
    in_c_locale(&mut ditto);
    run(ditto, "ditto").await?;
    // The volume's root is the folder's root: same mode, as `-srcfolder` gave it.
    std::fs::set_permissions(&work.mount, std::fs::Permissions::from_mode(src_mode))?;

    mounted.detach().await
}

/// The image size for `src`'s tree, in MiB: every file rounded up to whole
/// blocks, a block per entry for the catalog, a sixteenth more for slack, and
/// [`FS_OVERHEAD`]. Symlinks are not followed; a hard link counts each time,
/// which only over-sizes.
fn volume_size_mib(src: &Path) -> std::io::Result<u64> {
    let mut bytes = 0u64;
    let mut stack = vec![src.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let meta = entry.path().symlink_metadata()?;
            bytes = bytes.saturating_add(BLOCK);
            if meta.is_dir() {
                stack.push(entry.path());
            } else if meta.is_file() {
                bytes = bytes.saturating_add(meta.len().div_ceil(BLOCK) * BLOCK);
            }
        }
    }
    Ok(size_mib_for(bytes))
}

/// [`volume_size_mib`]'s arithmetic on a tree of `bytes`.
fn size_mib_for(bytes: u64) -> u64 {
    let total = bytes.saturating_add(bytes / 16).saturating_add(FS_OVERHEAD);
    total.div_ceil(1024 * 1024)
}

fn create_args(volname: &str, size_mib: u64, image: &Path) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = [
        "create",
        "-size",
        &format!("{size_mib}m"),
        "-fs",
        "HFS+",
        "-volname",
        volname,
        "-layout",
        "GPTSPUD",
        "-imagekey",
        "diskimage-class=CRawDiskImage",
        "-o",
    ]
    .iter()
    .map(Into::into)
    .collect();
    args.push(image.into());
    args
}

fn attach_args(image: &Path, mount: &Path) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = [
        "attach",
        "-nobrowse",
        "-noautoopen",
        "-owners",
        "on",
        "-mountpoint",
    ]
    .iter()
    .map(Into::into)
    .collect();
    args.push(mount.into());
    args.push(image.into());
    args
}

fn detach_args(mount: &Path, force: bool) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = vec!["detach".into()];
    if force {
        args.push("-force".into());
    }
    args.push(mount.into());
    args
}

fn hdiutil(args: Vec<std::ffi::OsString>) -> Command {
    let mut cmd = Command::new(HDIUTIL);
    cmd.args(args);
    in_c_locale(&mut cmd);
    cmd
}

/// English messages whatever the host's language, so a logged failure reads
/// the same on every host.
fn in_c_locale(cmd: &mut Command) {
    cmd.env("LC_ALL", "C").env("LANG", "C");
}

/// Run `cmd` to its end; an error names `what`, its exit status and what it
/// printed.
async fn run(cmd: Command, what: &str) -> anyhow::Result<()> {
    let out = crate::untrusted::output_capped(cmd, OUTPUT_CAP, what).await?;
    if out.status.success() {
        return Ok(());
    }
    anyhow::bail!("{}", failure(what, &out))
}

/// `what exited with <status>`, then the tool's own words: stderr first, as it
/// says why, then stdout. Safe to print, and cut to [`ERROR_TEXT_MAX`].
fn failure(what: &str, out: &Output) -> String {
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let said: Vec<&str> = [stderr.trim(), stdout.trim()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();
    if said.is_empty() {
        return format!("{what} exited with {} and printed nothing", out.status);
    }
    format!(
        "{what} exited with {}: {}",
        out.status,
        crate::setup::tools::sanitize_child_output(&said.join("\n"), ERROR_TEXT_MAX)
    )
}

/// A volume faber attached. [`Mounted::detach`] takes it down; dropped while
/// still attached (an error, or the build's future dropped), it is
/// force-detached, so no build leaves a mount behind in a directory about to
/// be removed.
struct Mounted {
    mount: Option<PathBuf>,
}

impl Mounted {
    fn new(mount: PathBuf) -> Self {
        Self { mount: Some(mount) }
    }

    /// Detach, retrying a busy volume, then forcing it: the mount point sits in
    /// a private directory, so whatever holds it is in faber's own way, and the
    /// copy has finished. Every attempt's words are kept for the error.
    async fn detach(mut self) -> anyhow::Result<()> {
        let Some(mount) = self.mount.take() else {
            return Ok(());
        };
        let mut said = Vec::new();
        for attempt in 0..=DETACH_ATTEMPTS {
            let force = attempt == DETACH_ATTEMPTS;
            let what = if force {
                "hdiutil detach -force"
            } else {
                "hdiutil detach"
            };
            match run(hdiutil(detach_args(&mount, force)), what).await {
                Ok(()) => return Ok(()),
                Err(e) => said.push(format!("{e:#}")),
            }
            if !force {
                tokio::time::sleep(Duration::from_secs(1 << attempt)).await;
            }
        }
        // Not detached even by force: leave it for the drop guard's last try
        // and say everything each attempt said.
        self.mount = Some(mount);
        anyhow::bail!("the new volume would not detach: {}", said.join("; "))
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        if let Some(mount) = self.mount.take() {
            let _ = std::process::Command::new(HDIUTIL)
                .args(detach_args(&mount, true))
                .env("LC_ALL", "C")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;

    fn out(code: i32, stdout: &str, stderr: &str) -> Output {
        Output {
            status: ExitStatus::from_raw(code << 8),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    fn strs(args: &[std::ffi::OsString]) -> Vec<String> {
        args.iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn a_failure_carries_the_tools_own_words() {
        // The failure that went unexplained: -srcfolder's unmount of
        // /Volumes/FABERTOOLS refused while another process held it open.
        let e = failure(
            "hdiutil create",
            &out(1, "", "hdiutil: create failed - Resource busy\n"),
        );
        assert_eq!(
            e,
            "hdiutil create exited with exit status: 1: hdiutil: create failed - Resource busy"
        );
    }

    #[test]
    fn a_silent_failure_says_it_was_silent() {
        let e = failure("ditto", &out(1, "", "  \n"));
        assert_eq!(e, "ditto exited with exit status: 1 and printed nothing");
    }

    #[test]
    fn stderr_leads_and_stdout_follows() {
        let e = failure("hdiutil attach", &out(2, "/dev/disk9\n", "attach failed\n"));
        assert!(e.ends_with(": attach failed\n/dev/disk9"), "{e}");
    }

    #[test]
    fn a_failures_words_are_made_safe_and_cut() {
        let e = failure(
            "hdiutil create",
            &out(1, "", "create failed - \u{1b}[31mРесурс"),
        );
        assert!(e.ends_with("create failed - ?[31m??????"), "{e}");
        let long = "x".repeat(ERROR_TEXT_MAX + 10);
        let e = failure("hdiutil create", &out(1, "", &long));
        assert!(e.ends_with("(output cut)"), "{e}");
    }

    #[test]
    fn the_image_is_made_blank_raw_gpt_and_hfs_plus() {
        let args = strs(&create_args(
            "FABERTOOLS",
            150,
            Path::new("/s/x.img.building.dmg"),
        ));
        assert_eq!(
            args,
            [
                "create",
                "-size",
                "150m",
                "-fs",
                "HFS+",
                "-volname",
                "FABERTOOLS",
                "-layout",
                "GPTSPUD",
                "-imagekey",
                "diskimage-class=CRawDiskImage",
                "-o",
                "/s/x.img.building.dmg",
            ]
        );
        // Never the form that mounts a scratch copy under /Volumes.
        assert!(!args.iter().any(|a| a == "-srcfolder"));
    }

    #[test]
    fn the_volume_is_mounted_privately_with_owners_honoured() {
        let args = strs(&attach_args(Path::new("/s/x.dmg"), Path::new("/s/x.mnt")));
        assert_eq!(
            args,
            [
                "attach",
                "-nobrowse",
                "-noautoopen",
                "-owners",
                "on",
                "-mountpoint",
                "/s/x.mnt",
                "/s/x.dmg",
            ]
        );
        assert_eq!(
            strs(&detach_args(Path::new("/s/x.mnt"), false)),
            ["detach", "/s/x.mnt"]
        );
        assert_eq!(
            strs(&detach_args(Path::new("/s/x.mnt"), true)),
            ["detach", "-force", "/s/x.mnt"]
        );
    }

    #[test]
    fn the_scratch_paths_sit_beside_out_and_keep_its_dots() {
        let w = Work::beside(Path::new("/s/runner-2.339.0-agent-0.4.0.gabc-1234-l1.img"));
        assert_eq!(
            w.image,
            Path::new("/s/runner-2.339.0-agent-0.4.0.gabc-1234-l1.img.building.dmg")
        );
        assert_eq!(
            w.mount,
            Path::new("/s/runner-2.339.0-agent-0.4.0.gabc-1234-l1.img.mnt")
        );
    }

    #[test]
    fn the_size_covers_the_tree_with_room_for_the_filesystem() {
        assert_eq!(size_mib_for(0), 16);
        // A tools disk's worth: a ~130 MB tarball and a small agent.
        let tree = 130 * 1024 * 1024;
        let mib = size_mib_for(tree);
        assert!(mib * 1024 * 1024 >= tree + tree / 16 + FS_OVERHEAD, "{mib}");
        assert!(mib < 160, "{mib}");
    }

    #[test]
    fn the_size_counts_blocks_and_entries_not_bytes() {
        let dir =
            std::env::temp_dir().join(format!("faber-hfs-size-{}-{}", std::process::id(), line!()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a"), b"x").unwrap();
        std::fs::write(dir.join("sub/b"), vec![0u8; 5000]).unwrap();
        std::os::unix::fs::symlink("/nonexistent", dir.join("link")).unwrap();
        // a: entry + 1 block; sub: entry; sub/b: entry + 2 blocks; link: entry.
        let tree = 7 * BLOCK;
        assert_eq!(volume_size_mib(&dir).unwrap(), size_mib_for(tree));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The real thing, on macOS: build a volume, then mount the result read-only
    /// and read it back, owners honoured, as the guest does.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn hdiutil_builds_a_volume_the_guest_can_read() {
        let base = std::env::temp_dir().join(format!("faber-hfs-real-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&base)
                .unwrap();
        }
        let src = base.join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("faber-agent"), b"#!/bin/sh\n").unwrap();
        std::fs::write(src.join("manifest.json"), b"{}").unwrap();
        std::fs::set_permissions(
            src.join("faber-agent"),
            std::fs::Permissions::from_mode(0o555),
        )
        .unwrap();
        std::fs::set_permissions(
            src.join("manifest.json"),
            std::fs::Permissions::from_mode(0o444),
        )
        .unwrap();
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o755)).unwrap();
        let out = base.join("disk.v1.img");

        build_volume(&src, &out, "FABERTEST").await.unwrap();

        let image = std::fs::read(&out).unwrap();
        assert_eq!(&image[512..520], b"EFI PART", "a GPT disk");
        let first_lba = u64::from_le_bytes(image[1024 + 32..1024 + 40].try_into().unwrap());
        let vh = (first_lba * 512 + 1024) as usize;
        assert_eq!(
            &image[vh..vh + 2],
            b"H+",
            "an HFS+ volume in the first partition"
        );
        assert!(!base.join("disk.v1.img.building.dmg").exists());
        assert!(!base.join("disk.v1.img.mnt").exists());

        let mnt = base.join("check");
        std::fs::create_dir(&mnt).unwrap();
        run(
            hdiutil(
                [
                    "attach",
                    "-readonly",
                    "-nobrowse",
                    "-noautoopen",
                    "-owners",
                    "on",
                    "-mountpoint",
                ]
                .iter()
                .map(Into::into)
                .chain([mnt.clone().into_os_string(), out.clone().into_os_string()])
                .collect(),
            ),
            "hdiutil attach (check)",
        )
        .await
        .unwrap();
        let checked = Mounted::new(mnt.clone());
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        let agent = std::fs::read(mnt.join("faber-agent"));
        let modes = (
            mode(&mnt),
            mode(&mnt.join("faber-agent")),
            mode(&mnt.join("manifest.json")),
        );
        checked.detach().await.unwrap();
        std::fs::remove_dir_all(&base).unwrap();
        assert_eq!(agent.unwrap(), b"#!/bin/sh\n");
        assert_eq!(modes, (0o755, 0o555, 0o444));
    }
}
