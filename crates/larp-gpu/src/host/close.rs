//! Opt-in recovery when a host command list fails
//! `ID3D12GraphicsCommandList::Close()` with `E_INVALIDARG`
//! (`LARP_CLOSE_RECOVER=1`, off by default).
//!
//! One invalid command in a recorded list causes `Close()` to return
//! `E_INVALIDARG`, which by default ends the run immediately so recording bugs
//! are not masked. When `LARP_CLOSE_RECOVER=1` is explicitly enabled, because
//! the list was never submitted we reset it onto a fresh allocator lease, close
//! it empty, and clear all CPU-side bookkeeping (`HostList::clear`) so that
//! neither discarded commands nor stale deferred copies/texture layouts take
//! effect. Non-`E_INVALIDARG` failures (such as `DXGI_ERROR_DEVICE_REMOVED`,
//! `DXGI_ERROR_DEVICE_HUNG`, `DXGI_ERROR_DEVICE_RESET`, or `E_OUTOFMEMORY`)
//! always remain fatal. Recovery also stops after [`MOST_RECOVERED`] failed
//! closes or if closing the empty list fails.

use super::*;
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
};

/// Maximum number of failed closes recovered in one run; past this, fail fatally.
const MOST_RECOVERED: u32 = 1000;

/// Number of lists closed empty so far in this run.
static RECOVERED: AtomicU32 = AtomicU32::new(0);

/// Whether `LARP_CLOSE_RECOVER` is enabled (opt-in; off by default).
fn close_recover_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| larp_core::switch::on("LARP_CLOSE_RECOVER"))
}

/// Only `E_INVALIDARG` (an invalid recorded command) is eligible for empty-close
/// recovery. Device removal, OOM, and other fatal HRESULTs must not be masked.
fn is_recoverable_error(code: windows::core::HRESULT) -> bool {
    code == windows::Win32::Foundation::E_INVALIDARG
}

/// Whether `code` indicates GPU device removal/hang/reset rather than an
/// invalid recorded command.
fn is_device_removed_error(code: windows::core::HRESULT) -> bool {
    matches!(code, DXGI_ERROR_DEVICE_REMOVED | DXGI_ERROR_DEVICE_HUNG | DXGI_ERROR_DEVICE_RESET)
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
    /// Closes the list; if `Close()` fails with `E_INVALIDARG` and
    /// `LARP_CLOSE_RECOVER=1`, resets and closes it empty via
    /// [`HostList::close_empty_after_failure`], otherwise aborts.
    pub(super) fn close_or_recover(&self) {
        self.close_forced_with(test_close_fail(), close_recover_enabled());
    }

    fn close_forced_with(&self, force_fail: bool, recover_enabled: bool) {
        // SAFETY: our list, open for recording.
        let closed = unsafe { self.list.Close() };
        let closed = match closed {
            Ok(()) if force_fail => {
                Err(windows::core::Error::from_hresult(windows::Win32::Foundation::E_INVALIDARG))
            }
            other => other,
        };
        if let Err(e) = closed
            && !self.close_empty_after_failure(&e, recover_enabled)
        {
            let code = e.code();
            if code == windows::Win32::Foundation::E_OUTOFMEMORY {
                fail(format_args!(
                    "a host command list did not close ({e}): the PC ran out of memory"
                ));
            }
            if is_device_removed_error(code) {
                fail(format_args!(
                    "a host command list did not close ({e}): the graphics device was removed or reset"
                ));
            }
            fail(format_args!(
                "a host command list did not close ({e}): a command recorded into it was invalid"
            ));
        }
    }

    /// Resets the failed list onto a fresh allocator lease, closes it empty,
    /// and clears its CPU-side recording bookkeeping so discarded work cannot
    /// desynchronize deferred copies or tracked texture layouts.
    /// Returns false if recovery is disabled, the HRESULT is not `E_INVALIDARG`,
    /// the cap is exceeded, or closing empty fails.
    fn close_empty_after_failure(&self, e: &windows::core::Error, recover_enabled: bool) -> bool {
        if !recover_enabled || !is_recoverable_error(e.code()) {
            return false;
        }
        let n = RECOVERED.fetch_add(1, Ordering::Relaxed) + 1;
        if !recover_allowed(true, n) {
            return false;
        }
        // SAFETY: the list was never submitted since it was last opened;
        // `open_side` drops the failed recording's lease and resets the list
        // onto a fresh allocator lease, then we close it empty.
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
        // Discard all recorded CPU-side state (kept objects, deferred copies/
        // writes, tracked texture layout entries, scratch chunks, queries, and
        // zones) because the GPU commands were discarded. `leases[LEASE_LIST]`
        // stays intact for the closed empty list and is marked not-recording by
        // `HostList::close`'s subsequent `closed_side(LEASE_LIST)`.
        self.clear();
        if n <= 20 || n.is_power_of_two() {
            tracing::warn!(
                error = %e,
                recovered = n,
                "CLOSE_RECOVER: a host command list did not close (E_INVALIDARG); \
                 it was closed empty and its recorded state cleared \
                 (unset LARP_CLOSE_RECOVER to abort instead)"
            );
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG, E_OUTOFMEMORY};

    #[test]
    fn close_recovery_stops_at_its_limit_or_when_switched_off() {
        assert!(recover_allowed(true, 1));
        assert!(recover_allowed(true, MOST_RECOVERED));
        assert!(!recover_allowed(true, MOST_RECOVERED + 1));
        assert!(!recover_allowed(false, 1));
    }

    #[test]
    fn close_recovery_only_accepts_e_invalidarg() {
        assert!(is_recoverable_error(E_INVALIDARG));
        assert!(!is_recoverable_error(DXGI_ERROR_DEVICE_REMOVED));
        assert!(!is_recoverable_error(DXGI_ERROR_DEVICE_HUNG));
        assert!(!is_recoverable_error(DXGI_ERROR_DEVICE_RESET));
        assert!(!is_recoverable_error(E_OUTOFMEMORY));
        assert!(!is_recoverable_error(E_FAIL));

        assert!(is_device_removed_error(DXGI_ERROR_DEVICE_REMOVED));
        assert!(is_device_removed_error(DXGI_ERROR_DEVICE_HUNG));
        assert!(is_device_removed_error(DXGI_ERROR_DEVICE_RESET));
        assert!(!is_device_removed_error(E_INVALIDARG));
        assert!(!is_device_removed_error(E_OUTOFMEMORY));
    }

    #[test]
    fn close_fail_hook_fails_every_nth_close() {
        assert!(!fails_at(0, 3));
        assert!(fails_at(1, 1));
        assert!(!fails_at(3, 2));
        assert!(fails_at(3, 3));
        assert!(fails_at(3, 6));
    }

    /// Exercises `close_empty_after_failure` on a live native D3D12 device:
    /// runs 500 record/close/submit/retire cycles with synthetic `E_INVALIDARG`
    /// every 50th close plus a second sibling list sharing the thread's
    /// allocator pool, verifying allocator leases, kept/held resource release,
    /// cleared deferred/layout bookkeeping, empty-list GPU execution, and clean
    /// command-list reuse afterward.
    #[test]
    fn native_d3d12_close_recovery_preserves_leases_clears_bookkeeping_and_reuses_list() {
        let Some(host) = crate::host::host() else {
            return;
        };

        let heap_props = |ty| D3D12_HEAP_PROPERTIES {
            Type: ty,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_UNKNOWN,
            MemoryPoolPreference: D3D12_MEMORY_POOL_UNKNOWN,
            CreationNodeMask: 0,
            VisibleNodeMask: 0,
        };
        let buf_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Alignment: 0,
            Width: 256,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_NONE,
        };
        let mut src: Option<ID3D12Resource> = None;
        let mut dst: Option<ID3D12Resource> = None;
        // SAFETY: creating two 256-byte buffers on our live host D3D12 device.
        unsafe {
            host.device
                .CreateCommittedResource(
                    &heap_props(D3D12_HEAP_TYPE_UPLOAD),
                    D3D12_HEAP_FLAG_NONE,
                    &buf_desc,
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                    None,
                    &mut src,
                )
                .expect("create upload buffer");
            host.device
                .CreateCommittedResource(
                    &heap_props(D3D12_HEAP_TYPE_READBACK),
                    D3D12_HEAP_FLAG_NONE,
                    &buf_desc,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut dst,
                )
                .expect("create readback buffer");
        }
        let src = src.unwrap();
        let dst = dst.unwrap();

        // Fill upload buffer with 0xA5 and zero readback buffer.
        // SAFETY: mapping upload/readback buffers for their 256-byte range.
        unsafe {
            let mut p = std::ptr::null_mut();
            src.Map(0, None, Some(&mut p)).expect("map src");
            std::ptr::write_bytes(p.cast::<u8>(), 0xA5, 256);
            src.Unmap(0, None);
        }

        let queue: ID3D12CommandQueue = unsafe {
            host.device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            })
        }
        .expect("create direct queue");
        let fence: ID3D12Fence = unsafe { host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }
            .expect("create fence");
        let event = unsafe {
            windows::Win32::System::Threading::CreateEventW(None, false, false, None)
        }
        .expect("create fence event");
        let mut fence_value = 0u64;

        let submit_and_wait = |list: &HostList, fence_value: &mut u64| {
            let cmd: ID3D12CommandList = list.list.cast().expect("cast command list");
            // SAFETY: `list` is closed and valid; we wait on `fence` before reuse.
            unsafe {
                queue.ExecuteCommandLists(&[Some(cmd)]);
                *fence_value += 1;
                queue.Signal(&fence, *fence_value).expect("signal fence");
                if fence.GetCompletedValue() < *fence_value {
                    fence
                        .SetEventOnCompletion(*fence_value, event)
                        .expect("set fence event");
                    windows::Win32::System::Threading::WaitForSingleObject(event, 10_000);
                }
            }
            assert!(
                unsafe { host.device.GetDeviceRemovedReason() }.is_ok(),
                "device must stay healthy after submitting list"
            );
        };

        let read_dst = || -> [u8; 256] {
            let mut out = [0u8; 256];
            // SAFETY: GPU work has completed on the fence.
            unsafe {
                let mut p = std::ptr::null_mut();
                dst.Map(0, None, Some(&mut p)).expect("map dst");
                std::ptr::copy_nonoverlapping(p.cast::<u8>(), out.as_mut_ptr(), 256);
                dst.Unmap(0, None);
            }
            out
        };
        let zero_dst = || {
            // SAFETY: GPU work has completed on the fence.
            unsafe {
                let mut p = std::ptr::null_mut();
                dst.Map(0, None, Some(&mut p)).expect("map dst");
                std::ptr::write_bytes(p.cast::<u8>(), 0x00, 256);
                dst.Unmap(0, None);
            }
        };

        let list = host.new_list().expect("new HostList");
        let sibling = host.new_list().expect("sibling HostList");
        sibling.close();
        sibling.release();

        let alive_before = crate::allocators::alive_count();
        let mut recovered = 0u32;

        // First verify that non-E_INVALIDARG errors are never recovered even when enabled.
        let dev_removed = windows::core::Error::from_hresult(DXGI_ERROR_DEVICE_REMOVED);
        assert!(!list.close_empty_after_failure(&dev_removed, true));
        let oom = windows::core::Error::from_hresult(E_OUTOFMEMORY);
        assert!(!list.close_empty_after_failure(&oom, true));
        list.close();
        list.release();
        list.reset();

        for iter in 1..=500u32 {
            let sentinel = Arc::new(());
            list.keep(&src);
            list.hold(Box::new(Arc::clone(&sentinel)));
            list.deferred().writes.push((0x1000, crate::queue::Written::Value(0x1234), 4));
            // SAFETY: open list, valid 256-byte buffers in matching states.
            unsafe {
                list.list.CopyBufferRegion(&dst, 0, &src, 0, 256);
            }

            let fail_this = fails_at(50, iter);
            if fail_this {
                zero_dst();
                list.close_forced_with(true, true);
                list.closed_side(LEASE_LIST);
                recovered += 1;

                // All CPU-side bookkeeping for discarded work must be cleared,
                // while the empty list keeps its closed allocator lease.
                assert!(!list.kept_for_test(&src), "kept resource must be cleared after empty close");
                assert_eq!(Arc::strong_count(&sentinel), 1, "held object must be dropped immediately");
                assert!(list.deferred().writes.is_empty(), "deferred writes must be cleared");
                assert!(list.entries.lock().unwrap().is_empty(), "layout entries must be cleared");
                assert!(!list.released(), "empty closed list must retain its lease until retirement");

                // Sibling list must be able to open on the same thread's allocator
                // right away, proving `closed_side(LEASE_LIST)` cleared `recording`.
                sibling.reset();
                sibling.close();
                sibling.release();

                // Submitting the empty-closed list must succeed without running
                // the discarded CopyBufferRegion.
                submit_and_wait(&list, &mut fence_value);
                assert_eq!(read_dst(), [0x00; 256], "discarded copy must not execute");
            } else {
                list.close_forced_with(false, true);
                list.closed_side(LEASE_LIST);
                assert!(list.kept_for_test(&src));
                assert_eq!(Arc::strong_count(&sentinel), 2);
                assert_eq!(list.deferred().writes.len(), 1);

                // Submit immediately after every recovered iteration (plus iter 1)
                // to prove the recovered list executes normal GPU work cleanly.
                if iter == 1 || fails_at(50, iter - 1) {
                    zero_dst();
                    submit_and_wait(&list, &mut fence_value);
                    assert_eq!(read_dst(), [0xA5; 256], "subsequent normal copy must execute");
                }
            }

            list.release();
            assert!(list.released());
            assert_eq!(Arc::strong_count(&sentinel), 1);
            list.reset();
        }

        list.close();
        list.release();
        // SAFETY: fence event handle owned by this test.
        let _ = unsafe { windows::Win32::Foundation::CloseHandle(event) };

        assert_eq!(recovered, 10);
        let alive_after = crate::allocators::alive_count();
        assert!(
            alive_after.saturating_sub(alive_before) <= 4,
            "allocator pool grew unexpectedly across 500 cycles: before={alive_before}, after={alive_after}"
        );
    }
}
