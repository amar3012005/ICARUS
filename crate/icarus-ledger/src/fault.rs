//! Crash points. With the `fault-injection` feature a test process stops at the point named
//! in `ICARUS_CRASH_AT`, without running destructors and without leaving a core dump; without it these calls are nothing.

#[cfg(feature = "fault-injection")]
pub(crate) fn armed(name: &str) -> bool {
    std::env::var("ICARUS_CRASH_AT").is_ok_and(|v| v == name)
}

#[cfg(not(feature = "fault-injection"))]
#[inline]
pub(crate) fn armed(_name: &str) -> bool {
    false
}

pub(crate) fn point(name: &str) {
    if armed(name) {
        std::process::exit(86);
    }
}
