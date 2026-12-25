// The clock every wait, timeout and elapsed time is measured on, in the launcher and in the
// guest agent.

import Darwin
import Foundation

/// A moment on this machine's monotonic clock, in seconds of uptime. Nothing sets this clock, so
/// a deadline on it fires after the time it names, whatever happens to the wall clock: a guest's
/// steps when it first syncs, soon after boot, and a host's can at any time.
///
/// It is `CLOCK_UPTIME_RAW`, the clock of the daemon's Rust `Instant` on macOS and of
/// `DispatchTime.now()`: it stands still while the machine sleeps. A VM does not run while its
/// host sleeps, so time asleep is never counted against a guest.
///
/// It is not a date, and nothing here makes it from one or into one: a moment that is recorded,
/// logged or sent stays a `Date`. A reading means nothing to another machine or after a reboot.
struct MonotonicTime: Comparable, Sendable {
    let uptime: TimeInterval

    static func now() -> MonotonicTime {
        MonotonicTime(uptime: TimeInterval(clock_gettime_nsec_np(CLOCK_UPTIME_RAW)) / 1_000_000_000)
    }

    static func + (time: MonotonicTime, seconds: TimeInterval) -> MonotonicTime {
        MonotonicTime(uptime: time.uptime + seconds)
    }

    static func < (a: MonotonicTime, b: MonotonicTime) -> Bool { a.uptime < b.uptime }

    /// Seconds from `earlier` to this moment; negative when `earlier` is the later one.
    func seconds(since earlier: MonotonicTime) -> TimeInterval { uptime - earlier.uptime }

    /// Seconds from now until this moment, at least 0.
    var secondsLeft: TimeInterval { max(0, seconds(since: .now())) }
}
