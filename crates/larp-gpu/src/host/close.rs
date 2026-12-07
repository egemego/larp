//! Recovery when a host command list fails `ID3D12GraphicsCommandList::Close()`
//! (`LARP_CLOSE_RECOVER`, on by default; `LARP_CLOSE_RECOVER=0` restores the
//! fatal abort).
//!
//! One invalid command in a recorded list causes `Close()` to return an error
//! (typically `E_INVALIDARG`), which previously ended the run immediately.
//! Because the list was never submitted, we can reset it onto a fresh allocator
//! lease and close it empty so that only that one list's commands are skipped
//! and the session continues. Recovery stops after [`MOST_RECOVERED`] failed
//! closes, if `LARP_CLOSE_RECOVER=0`, or if closing the empty list fails too.

use super::*;

/// Maximum number of failed closes recovered in one run; past this, fail fatally.
const MOST_RECOVERED: u32 = 1000;

/// Number of lists closed empty so far in this run.
static RECOVERED: AtomicU32 = AtomicU32::new(0);

/// Whether `LARP_CLOSE_RECOVER` is enabled (on by default; `0` disables).
fn close_recover_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("LARP_CLOSE_RECOVER").is_none_or(|v| v != "0"))
}

/// Whether the `n`-th failed close of the run (1-based) may be recovered.
fn recover_allowed(on: bool, n: u32) -> bool {
    on && n <= MOST_RECOVERED
}

/// Whether the `n`-th close (1-based) is failed on purpose for testing.
fn fails_at(every: u32, n: u32) -> bool {
    every != 0 && n.is_multiple_of(every)
}

/// `LARP_TEST_CLOSE_FAIL=n`: treats every `n`-th successful `Close()` as a
/// synthetic `E_INVALIDARG` failure to exercise recovery.
fn test_close_fail() -> bool {
    static EVERY: OnceLock<u32> = OnceLock::new();
    static CLOSES: AtomicU32 = AtomicU32::new(0);
    let every = *EVERY.get_or_init(|| {
        std::env::var("LARP_TEST_CLOSE_FAIL")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    });
    every != 0 && fails_at(every, CLOSES.fetch_add(1, Ordering::Relaxed) + 1)
}

impl HostList {
    /// Closes the list; if `Close()` fails, attempts to reset and close it
    /// empty via [`HostList::close_empty_after_failure`], otherwise aborts.
    pub(super) fn close_or_recover(&self) {
        self.close_forced(test_close_fail());
    }

    fn close_forced(&self, force_fail: bool) {
        // SAFETY: our list, open for recording.
        let closed = unsafe { self.list.Close() };
        let closed = match closed {
            Ok(()) if force_fail => {
                Err(windows::core::Error::from_hresult(windows::Win32::Foundation::E_INVALIDARG))
            }
            other => other,
        };
        if let Err(e) = closed
            && !self.close_empty_after_failure(&e)
        {
            if e.code() == windows::Win32::Foundation::E_OUTOFMEMORY {
                fail(format_args!(
                    "a host command list did not close ({e}): the PC ran out of memory"
                ));
            }
            fail(format_args!(
                "a host command list did not close ({e}): a command recorded into it was invalid"
            ));
        }
    }

    /// Resets the failed list onto a fresh allocator lease and closes it empty.
    /// Returns false if recovery is disabled, over the cap, or fails again.
    fn close_empty_after_failure(&self, e: &windows::core::Error) -> bool {
        let n = RECOVERED.fetch_add(1, Ordering::Relaxed) + 1;
        if !recover_allowed(close_recover_enabled(), n) {
            return false;
        }
        // SAFETY: the list was never submitted since it was last opened;
        // `open_side` resets it onto a fresh allocator lease, then we close it empty.
        let empty = self
            .open_side(LEASE_LIST, &self.list)
            .and_then(|()| unsafe { self.list.Close() });
        if let Err(again) = empty {
            tracing::error!(
                error = %again,
                "CLOSE_RECOVER: a host command list that did not close could not be closed empty either"
            );
            return false;
        }
        if n <= 20 || n.is_power_of_two() {
            tracing::warn!(
                error = %e,
                recovered = n,
                "CLOSE_RECOVER: a host command list did not close (a command recorded into it was invalid); \
                 it was closed empty, its work is left out of this submission and the game goes on \
                 (LARP_CLOSE_RECOVER=0 ends the run instead)"
            );
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_recovery_stops_at_its_limit_or_when_switched_off() {
        assert!(recover_allowed(true, 1));
        assert!(recover_allowed(true, MOST_RECOVERED));
        assert!(!recover_allowed(true, MOST_RECOVERED + 1));
        assert!(!recover_allowed(false, 1));
    }

    #[test]
    fn close_fail_hook_fails_every_nth_close() {
        assert!(!fails_at(0, 3));
        assert!(fails_at(1, 1));
        assert!(!fails_at(3, 2));
        assert!(fails_at(3, 3));
        assert!(fails_at(3, 6));
    }
}
