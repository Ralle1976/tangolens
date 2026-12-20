//! Lightweight optional background directory watcher.
//!
//! Uses Windows `FindFirstChangeNotificationW` + `WaitForMultipleObjects` with a
//! manual-reset stop event so idle CPU usage is 0% and shutdown is immediate.
//! Off by default — TangoLens stays pure scan-once-keep-in-RAM unless explicitly enabled.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

/// Non-blocking directory watcher that sets a dirty flag when monitored roots change.
pub struct DirWatcher {
    roots: Vec<PathBuf>,
    dirty: Arc<AtomicBool>,
    #[cfg(windows)]
    stop_event: isize,
    handle: Option<JoinHandle<()>>,
}

impl DirWatcher {
    /// Start watching `roots` recursively for file/dir create, delete, rename, size, or mtime changes.
    ///
    /// Returns `None` if `roots` is empty or the OS cannot arm a watcher on any supplied root.
    pub fn start(roots: Vec<PathBuf>) -> Option<Self> {
        let valid_roots: Vec<PathBuf> = roots.into_iter().filter(|p| p.is_dir()).collect();
        if valid_roots.is_empty() {
            return None;
        }

        #[cfg(windows)]
        {
            Self::start_windows(valid_roots)
        }
        #[cfg(not(windows))]
        {
            let _ = valid_roots;
            None
        }
    }

    /// Return the root paths currently monitored by this watcher.
    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// Return `true` if any change notification has arrived since creation or the last `clear_dirty()`.
    pub fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Acquire)
    }

    /// Clear the dirty flag (for example right after launching a user-requested refresh scan).
    pub fn clear_dirty(&self) {
        self.dirty.store(false, Ordering::Release);
    }

    #[cfg(windows)]
    fn start_windows(roots: Vec<PathBuf>) -> Option<Self> {
        use std::ffi::c_void;
        use std::os::windows::ffi::OsStrExt;

        const FILE_NOTIFY_CHANGE_FILE_NAME: u32 = 0x0000_0001;
        const FILE_NOTIFY_CHANGE_DIR_NAME: u32 = 0x0000_0002;
        const FILE_NOTIFY_CHANGE_SIZE: u32 = 0x0000_0008;
        const FILE_NOTIFY_CHANGE_LAST_WRITE: u32 = 0x0000_0010;
        const NOTIFY_MASK: u32 = FILE_NOTIFY_CHANGE_FILE_NAME
            | FILE_NOTIFY_CHANGE_DIR_NAME
            | FILE_NOTIFY_CHANGE_SIZE
            | FILE_NOTIFY_CHANGE_LAST_WRITE;
        const WAIT_OBJECT_0: u32 = 0x0000_0000;
        const WAIT_TIMEOUT: u32 = 0x0000_0102;
        const INFINITE: u32 = 0xFFFF_FFFF;
        const MAXIMUM_WAIT_OBJECTS: usize = 64;
        const INVALID_HANDLE_VALUE: isize = -1;

        #[link(name = "kernel32")]
        extern "system" {
            fn CreateEventW(
                lp_event_attributes: *mut c_void,
                b_manual_reset: i32,
                b_initial_state: i32,
                lp_name: *const u16,
            ) -> *mut c_void;
            fn SetEvent(h_event: *mut c_void) -> i32;
            fn CloseHandle(h_object: *mut c_void) -> i32;
            fn FindFirstChangeNotificationW(
                lp_path_name: *const u16,
                b_watch_subtree: i32,
                dw_notify_filter: u32,
            ) -> *mut c_void;
            fn FindNextChangeNotification(h_change_handle: *mut c_void) -> i32;
            fn FindCloseChangeNotification(h_change_handle: *mut c_void) -> i32;
            fn WaitForMultipleObjects(
                n_count: u32,
                lp_handles: *const *mut c_void,
                b_wait_all: i32,
                dw_milliseconds: u32,
            ) -> u32;
            fn WaitForSingleObject(h_handle: *mut c_void, dw_milliseconds: u32) -> u32;
        }

        let stop_raw = unsafe { CreateEventW(std::ptr::null_mut(), 1, 0, std::ptr::null()) };
        if stop_raw.is_null() {
            return None;
        }
        let stop_event = stop_raw as isize;

        let mut change_handles: Vec<isize> = Vec::new();
        for root in roots.iter().take(MAXIMUM_WAIT_OBJECTS - 1) {
            let mut wide: Vec<u16> = root.as_os_str().encode_wide().collect();
            wide.push(0);
            let h = unsafe { FindFirstChangeNotificationW(wide.as_ptr(), 1, NOTIFY_MASK) };
            let h_int = h as isize;
            if h_int != 0 && h_int != INVALID_HANDLE_VALUE {
                change_handles.push(h_int);
            }
        }

        if change_handles.is_empty() {
            unsafe {
                let _ = CloseHandle(stop_raw);
            }
            return None;
        }

        let dirty = Arc::new(AtomicBool::new(false));
        let dirty_worker = Arc::clone(&dirty);

        let spawned = std::thread::Builder::new()
            .name("tangolens-watcher".to_string())
            .spawn(move || {
                let mut wait_list: Vec<*mut c_void> = Vec::with_capacity(1 + change_handles.len());
                wait_list.push(stop_event as *mut c_void);
                for &h in &change_handles {
                    wait_list.push(h as *mut c_void);
                }

                loop {
                    let res = unsafe {
                        WaitForMultipleObjects(
                            wait_list.len() as u32,
                            wait_list.as_ptr(),
                            0,
                            INFINITE,
                        )
                    };
                    if res == WAIT_OBJECT_0 {
                        break;
                    }
                    let idx = (res.wrapping_sub(WAIT_OBJECT_0)) as usize;
                    if idx >= 1 && idx < wait_list.len() {
                        dirty_worker.store(true, Ordering::Release);
                        let changed_handle = wait_list[idx];
                        // Debounce bursts briefly while still waking immediately on stop_event.
                        let debounce =
                            unsafe { WaitForSingleObject(stop_event as *mut c_void, 250) };
                        if debounce != WAIT_TIMEOUT {
                            break;
                        }
                        if unsafe { FindNextChangeNotification(changed_handle) } == 0 {
                            break;
                        }
                    } else {
                        break;
                    }
                }

                for h in change_handles {
                    unsafe {
                        let _ = FindCloseChangeNotification(h as *mut c_void);
                    }
                }
            });

        match spawned {
            Ok(handle) => Some(Self {
                roots,
                dirty,
                stop_event,
                handle: Some(handle),
            }),
            Err(_) => {
                for h_root in &roots {
                    let _ = h_root;
                }
                unsafe {
                    let _ = SetEvent(stop_raw);
                    let _ = CloseHandle(stop_raw);
                }
                None
            }
        }
    }
}

impl Drop for DirWatcher {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            use std::ffi::c_void;
            #[link(name = "kernel32")]
            extern "system" {
                fn SetEvent(h_event: *mut c_void) -> i32;
                fn CloseHandle(h_object: *mut c_void) -> i32;
            }
            if self.stop_event != 0 {
                unsafe {
                    let _ = SetEvent(self.stop_event as *mut c_void);
                }
            }
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
            if self.stop_event != 0 {
                unsafe {
                    let _ = CloseHandle(self.stop_event as *mut c_void);
                }
                self.stop_event = 0;
            }
        }
        #[cfg(not(windows))]
        {
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    #[cfg(windows)]
    #[test]
    fn windows_watcher_detects_file_change_and_stops_cleanly() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("tangolens_watch_{nanos}"));
        fs::create_dir_all(&dir).unwrap();

        let watcher = DirWatcher::start(vec![dir.clone()]).expect("watcher should arm on temp dir");
        assert!(!watcher.is_dirty());

        fs::write(dir.join("ping.txt"), b"changed").unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !watcher.is_dirty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(
            watcher.is_dirty(),
            "expected watcher to detect created file"
        );

        watcher.clear_dirty();
        assert!(!watcher.is_dirty());

        let stop_start = Instant::now();
        drop(watcher);
        assert!(
            stop_start.elapsed() < Duration::from_secs(1),
            "watcher drop should return promptly"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
