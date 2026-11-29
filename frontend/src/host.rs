use serde::Serialize;
use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Serialize)]
struct RpcRequest<'a> {
    id: String,
    method: &'a str,
    params: Value,
}

pub struct HostBridge {
    child: Mutex<Option<Child>>,
    stdin: Mutex<Option<ChildStdin>>,
    next_id: AtomicU64,
}

impl HostBridge {
    pub fn spawn<F>(on_line: F) -> Option<Arc<Self>>
    where
        F: Fn(String) + Send + Sync + 'static,
    {
        let exe = find_metro_host_exe()?;
        let mut child = Command::new(exe)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .ok()?;

        let stdin = child.stdin.take()?;
        let stdout = child.stdout.take()?;

        let bridge = Arc::new(Self {
            child: Mutex::new(Some(child)),
            stdin: Mutex::new(Some(stdin)),
            next_id: AtomicU64::new(1),
        });

        thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    on_line(trimmed.to_string());
                }
            }
        });

        Some(bridge)
    }

    pub fn call(&self, id: Option<&str>, method: &str, params: Value) -> Result<String, String> {
        let req_id = id
            .map(str::to_owned)
            .unwrap_or_else(|| self.next_id.fetch_add(1, Ordering::Relaxed).to_string());
        let req = RpcRequest {
            id: req_id.clone(),
            method,
            params,
        };
        let payload = serde_json::to_string(&req).map_err(|e| e.to_string())?;
        let mut guard = self.stdin.lock().map_err(|_| "stdin lock poisoned")?;
        let stdin = guard.as_mut().ok_or("metro-host stdin closed")?;
        writeln!(stdin, "{payload}").map_err(|e| e.to_string())?;
        stdin.flush().map_err(|e| e.to_string())?;
        Ok(req_id)
    }

    pub fn shutdown(&self) {
        let _ = self.call(None, "system.shutdown", Value::Object(Default::default()));
        if let Ok(mut guard) = self.stdin.lock() {
            *guard = None;
        }
        if let Ok(mut guard) = self.child.lock()
            && let Some(mut child) = guard.take()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn find_metro_host_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    let sibling = dir.join("metro-host.exe");
    if sibling.is_file() {
        return Some(sibling);
    }
    // Check workspace target/{release,debug}/metro-host.exe from metrowin/frontend/target/{release,debug}
    let target_dir = dir.parent()?;
    let profile = dir.file_name().and_then(|n| n.to_str()).unwrap_or("release");
    let metrowin_dir = target_dir.parent()?.parent()?;
    let candidate = metrowin_dir.join("target").join(profile).join("metro-host.exe");
    if candidate.is_file() {
        return Some(candidate);
    }
    let release_fallback = metrowin_dir.join("target").join("release").join("metro-host.exe");
    release_fallback.is_file().then_some(release_fallback)
}
