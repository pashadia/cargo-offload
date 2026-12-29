//! What the workspace knows about the times of its units, so that a source
//! file never looks older than a unit of its earlier content.
//!
//! Cargo takes a unit for fresh when no source file is newer than the unit
//! (`docs/target-sync.md`, section "Local file times on the remote host").
//! The local time of a file says when it was written on the client, not when
//! its content reached the host. In between, the host can have built other
//! content: for a call that started later and overtook this one, or while
//! the file was edited. The checkout therefore compares each local time with
//! a time that no unit is newer than:
//!
//! - `$ws/last-build` holds the newest T of the calls so far, in
//!   nanoseconds. Its own file time is one nanosecond later. The units of a
//!   finished call have its T (D-043).
//! - `$ws/unsettled` exists from the checkout of a call until its units have
//!   their T. When the next call finds it, units can have times of the host
//!   clock: the call was cut off, the client has another system and does not
//!   track units, or the target folder is outside the work tree. The time in
//!   `$ws/last-build` is then the time of the host now.

use super::{call_times::CallTime, file_times::touch_stamp};
use crate::ShellWord;

/// The file that says that units can have times of the host clock.
pub(super) const UNSETTLED: &str = "\"$ws/unsettled\"";

/// The file whose time the files get that the checkout writes.
pub(super) const REWRITE_TIME: &str = "\"$ws/source-time\"";

/// Sets the shell variables that the checkout reads, and the time of
/// [`REWRITE_TIME`].
///
/// - `src_new` is not empty when no call built in the workspace, so every
///   file can take its local time.
/// - `src_keep`: no unit is newer than this time, in nanoseconds, so only a
///   later local time is applied.
/// - [`REWRITE_TIME`] gets T of the call when that is after `src_keep`, so
///   the units of the call are fresh for the next one; else the time of the
///   host now, or the one right after `src_keep` when that is later.
pub(super) fn push_read(text: &mut String, work_dir: &ShellWord, call: Option<CallTime>) {
    // The short sleep gives a file written after it a later time than any
    // unit: the kernel advances file times in steps of up to 10 ms. `date`
    // of macOS before 14.1 has no `%N`.
    text.push_str(&format!(
        r#"src_new=
src_keep=$(cat -- "$ws/last-build" 2>/dev/null) || :
case $src_keep in *[!0-9]*) src_keep= ;; esac
if [ -z "$src_keep" ] && [ ! -d "$ws/calls" ] && [ ! -e {work_dir}/target ]; then
  src_new=1
  src_keep=0
elif [ -z "$src_keep" ] || [ -e {UNSETTLED} ]; then
  src_now=$(date +%s%N)
  case $src_now in *[!0-9]*) src_now=$(($(date +%s) + 1))000000000 ;; esac
  if [ "$src_now" -gt "${{src_keep:-0}}" ]; then
    src_keep=$src_now
    printf '%s\n' "$src_keep" >"$ws/last-build"
  fi
  sleep 0.02
fi
: >{REWRITE_TIME}
"#
    ));
    if let Some(call) = call {
        text.push_str(&format!(
            "if [ \"$src_keep\" -lt {call} ]; then touch -m -d {} -- {REWRITE_TIME}; fi\n",
            touch_stamp(call.as_nanos()),
        ));
    }
    text.push_str(&format!(
        "if [ -f \"$ws/last-build\" ] && [ ! {REWRITE_TIME} -nt \"$ws/last-build\" ]; then\n  \
         touch -m -r \"$ws/last-build\" -- {REWRITE_TIME}\nfi\n"
    ));
}

/// Records T of the call before anything can build, unless `$ws/last-build`
/// has a later time.
pub(super) fn push_call(text: &mut String, call: CallTime) {
    let after = touch_stamp(call.as_nanos().saturating_add(1));
    text.push_str(&format!(
        ": >{UNSETTLED}\n\
         if [ \"$src_keep\" -lt {call} ]; then\n  \
         printf '%s\\n' {call} >\"$ws/last-build\"\n  \
         touch -m -d {after} -- \"$ws/last-build\"\nfi\n"
    ));
}
