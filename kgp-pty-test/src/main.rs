use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyModifiers};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use futures::StreamExt;
use nix::libc;
use nix::pty::openpty;
use nix::unistd::write;
use std::io::Read as _;
use std::os::unix::io::{AsRawFd, FromRawFd, RawFd};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

// ── Test definitions ──────────────────────────────────────────────

struct TestCase {
    name: &'static str,
    description: &'static str,
    expect_fail: bool,
}

const TESTS: &[TestCase] = &[
    // ── Group 1: Direct PTY write (baseline, should pass) ─────────
    TestCase {
        name: "direct_single_write",
        description: "Direct write APC to PTY master (baseline)",
        expect_fail: false,
    },
    // ── Group 2: Zellij-simulated intermediary (may reproduce timeout) ──
    TestCase {
        name: "zellij_read_then_respond",
        description: "Zellij-like: read child output, parse KGP, respond",
        expect_fail: false,
    },
    TestCase {
        name: "zellij_render_cycle_delay",
        description: "Zellij-like: response delayed by render cycle (~30ms)",
        expect_fail: false,
    },
    TestCase {
        name: "zellij_channel_writer_thread",
        description: "Zellij-like: response via channel → writer thread",
        expect_fail: false,
    },
    TestCase {
        name: "zellij_multi_chunk_full_flow",
        description: "Zellij-like: 3-chunk transfer, read-parse-respond after final",
        expect_fail: false,
    },
    TestCase {
        name: "zellij_response_during_child_write",
        description: "Response arrives while child is still writing chunks",
        expect_fail: false,
    },
    TestCase {
        name: "zellij_tcdrain_simulation",
        description: "Zellij-like: tcdrain() after write (blocking flush)",
        expect_fail: false,
    },
    TestCase {
        name: "zellij_large_output_before_response",
        description: "Child produces large output before response is sent",
        expect_fail: false,
    },
    // ── Group 3: tcdrain blocking — likely root cause ─────────────
    TestCase {
        name: "zellij_tcdrain_blocks_response",
        description: "Queued writes before APC response (fixed: no tcdrain on responses)",
        expect_fail: false,
    },
    TestCase {
        name: "zellij_render_write_then_response",
        description: "Multi-chunk + queued writes before APC response (fixed: no tcdrain)",
        expect_fail: false,
    },
];

// ── Parent process (test runner) ──────────────────────────────────

fn main() {
    if std::env::var("KGP_TEST_CHILD").is_ok() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(run_child());
        return;
    }

    println!("=== KGP PTY Timeout Reproduction Tests ===\n");

    let mut passed = 0;
    let mut failed = 0;
    let mut expected_fail = 0;

    for test in TESTS {
        print!("  [{}] {} ... ", test.name, test.description);
        match run_parent_test(test.name) {
            Ok(output) => {
                if test.expect_fail {
                    println!("UNEXPECTED PASS");
                    println!("    child stderr: {}", output.trim());
                    failed += 1;
                } else {
                    println!("PASS");
                    println!("    child stderr: {}", output.trim());
                    passed += 1;
                }
            },
            Err(e) => {
                if test.expect_fail {
                    println!("EXPECTED FAIL");
                    println!("    error: {}", e);
                    expected_fail += 1;
                } else {
                    println!("FAIL");
                    println!("    error: {}", e);
                    failed += 1;
                }
            },
        }
    }

    println!(
        "\n=== Results: {} passed, {} expected failures, {} unexpected ===",
        passed, expected_fail, failed
    );
    if failed > 0 {
        std::process::exit(1);
    }
}

// ── Helper: spawn child on PTY ────────────────────────────────────

struct PtyChild {
    child: std::process::Child,
    master_fd: RawFd,
}

fn spawn_child_on_pty(test_name: &str) -> Result<PtyChild, String> {
    let pty = openpty(None, None).map_err(|e| format!("openpty: {}", e))?;
    let master_fd: RawFd = pty.master;
    let slave_fd: RawFd = pty.slave;
    let slave_fd_dup = nix::unistd::dup(slave_fd).map_err(|e| format!("dup: {}", e))?;

    let child = Command::new(std::env::current_exe().unwrap())
        .env("KGP_TEST_CHILD", "1")
        .env("KGP_TEST_NAME", test_name)
        .stdin(unsafe { Stdio::from_raw_fd(slave_fd) })
        .stdout(unsafe { Stdio::from_raw_fd(slave_fd_dup) })
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn: {}", e))?;

    Ok(PtyChild { child, master_fd })
}

// ── Helper: non-blocking read from master ─────────────────────────

fn nonblocking_read(fd: RawFd, buf: &mut [u8]) -> isize {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        let n = libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len());
        libc::fcntl(fd, libc::F_SETFL, flags);
        n
    }
}

// ── Helper: blocking read from master (with timeout via poll) ─────

fn blocking_read_timeout(fd: RawFd, buf: &mut [u8], timeout_ms: i32) -> isize {
    unsafe {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ret = libc::poll(&mut pfd, 1, timeout_ms);
        if ret > 0 && (pfd.revents & libc::POLLIN) != 0 {
            libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len())
        } else {
            -1
        }
    }
}

// ── Helper: drain all readable data from master ───────────────────

fn drain_master(fd: RawFd) -> Vec<u8> {
    let mut all = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = nonblocking_read(fd, &mut buf);
        if n <= 0 {
            break;
        }
        all.extend_from_slice(&buf[..n as usize]);
    }
    all
}

// ── Helper: wait for child with timeout ───────────────────────────

fn wait_child(mut child: std::process::Child, timeout: Duration) -> Result<String, String> {
    let start = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut stderr_out = String::new();
                if let Some(mut stderr) = child.stderr.take() {
                    stderr.read_to_string(&mut stderr_out).ok();
                }
                if status.success() {
                    return Ok(stderr_out);
                } else {
                    return Err(format!("exit {}\n    stderr: {}", status, stderr_out));
                }
            },
            Ok(None) => {
                if start.elapsed() > timeout {
                    child.kill().ok();
                    let mut stderr_out = String::new();
                    if let Some(mut stderr) = child.stderr.take() {
                        stderr.read_to_string(&mut stderr_out).ok();
                    }
                    return Err(format!(
                        "timed out ({}s)\n    stderr: {}",
                        timeout.as_secs(),
                        stderr_out
                    ));
                }
                std::thread::sleep(Duration::from_millis(50));
            },
            Err(e) => return Err(format!("wait: {}", e)),
        }
    }
}

// ── Helper: simple APC response ───────────────────────────────────

const APC_OK: &[u8] = b"\x1b_Gi=1;OK\x1b\\";

// ── Helper: simulate Zellij's KGP parse from raw bytes ────────────
// Returns true if the bytes contain a final KGP chunk (m=0 or no m=)

fn scan_for_final_kgp_chunk(data: &[u8]) -> bool {
    // Simplified: look for APC start, then check for "m=0" or absence of "m=1"
    let s = String::from_utf8_lossy(data);
    if !s.contains("\x1b_G") {
        return false;
    }
    // If contains m=1, it's a continuation chunk
    if s.contains("m=1") {
        return false;
    }
    // m=0 or no m= → final chunk
    true
}

// ── Parent test dispatcher ────────────────────────────────────────

fn run_parent_test(test_name: &str) -> Result<String, String> {
    match test_name {
        "direct_single_write" => test_direct_single_write(),
        "zellij_read_then_respond" => test_zellij_read_then_respond(),
        "zellij_render_cycle_delay" => test_zellij_render_cycle_delay(),
        "zellij_channel_writer_thread" => test_zellij_channel_writer_thread(),
        "zellij_multi_chunk_full_flow" => test_zellij_multi_chunk_full_flow(),
        "zellij_response_during_child_write" => test_zellij_response_during_child_write(),
        "zellij_tcdrain_simulation" => test_zellij_tcdrain_simulation(),
        "zellij_large_output_before_response" => test_zellij_large_output_before_response(),
        "zellij_tcdrain_blocks_response" => test_zellij_tcdrain_blocks_response(),
        "zellij_render_write_then_response" => test_zellij_render_write_then_response(),
        _ => Err(format!("unknown test: {}", test_name)),
    }
}

// ── Test 1: Direct write (baseline) ──────────────────────────────

fn test_direct_single_write() -> Result<String, String> {
    let pc = spawn_child_on_pty("await_response")?;
    std::thread::sleep(Duration::from_millis(200));
    write(pc.master_fd, APC_OK).map_err(|e| format!("write: {}", e))?;
    wait_child(pc.child, Duration::from_secs(3))
}

// ── Test 2: Zellij-like read → parse → respond ──────────────────

fn test_zellij_read_then_respond() -> Result<String, String> {
    let pc = spawn_child_on_pty("write_final_chunk_then_await")?;

    // Wait for child to write its KGP chunk, then read it from master
    let mut buf = [0u8; 4096];
    let n = blocking_read_timeout(pc.master_fd, &mut buf, 2000);
    if n <= 0 {
        return Err("failed to read child's KGP chunk from master".into());
    }
    let data = &buf[..n as usize];
    eprintln!(
        "    zellij read {} bytes: {:?}",
        n,
        String::from_utf8_lossy(data)
    );

    // Simulate Zellij's APC parsing + KGP command processing
    if scan_for_final_kgp_chunk(data) {
        // Respond immediately (no extra delay)
        write(pc.master_fd, APC_OK).map_err(|e| format!("write: {}", e))?;
    }

    wait_child(pc.child, Duration::from_secs(3))
}

// ── Test 3: render cycle delay ───────────────────────────────────
// In Zellij, pending_messages_to_pty is drained during render(), not immediately.
// Render runs at ~30fps → up to ~33ms delay.

fn test_zellij_render_cycle_delay() -> Result<String, String> {
    let pc = spawn_child_on_pty("write_final_chunk_then_await")?;

    let mut buf = [0u8; 4096];
    let n = blocking_read_timeout(pc.master_fd, &mut buf, 2000);
    if n <= 0 {
        return Err("failed to read child's KGP chunk".into());
    }

    // Simulate: KGP parsed → response queued → wait for render cycle
    std::thread::sleep(Duration::from_millis(33));

    write(pc.master_fd, APC_OK).map_err(|e| format!("write: {}", e))?;
    wait_child(pc.child, Duration::from_secs(3))
}

// ── Test 4: channel + writer thread ──────────────────────────────
// Zellij sends PtyWriteInstruction::Write via unbounded channel
// to a dedicated pty_writer thread.

fn test_zellij_channel_writer_thread() -> Result<String, String> {
    let pc = spawn_child_on_pty("write_final_chunk_then_await")?;
    let master_fd = pc.master_fd;

    let mut buf = [0u8; 4096];
    let n = blocking_read_timeout(master_fd, &mut buf, 2000);
    if n <= 0 {
        return Err("failed to read child's KGP chunk".into());
    }

    // Simulate channel send → writer thread receives → writes to PTY
    let (tx, rx) = mpsc::channel::<Vec<u8>>();

    // Writer thread (like Zellij's pty_writer_main)
    let writer_handle = std::thread::spawn(move || {
        if let Ok(data) = rx.recv_timeout(Duration::from_secs(2)) {
            write(master_fd, &data).ok();
            // Simulate tcdrain
            unsafe {
                libc::tcdrain(master_fd);
            }
        }
    });

    // Simulate render cycle delay before dispatch
    std::thread::sleep(Duration::from_millis(33));

    // Dispatch via channel (like send_to_pty_writer)
    tx.send(APC_OK.to_vec())
        .map_err(|e| format!("send: {}", e))?;

    writer_handle
        .join()
        .map_err(|_| "writer thread panic".to_string())?;
    wait_child(pc.child, Duration::from_secs(3))
}

// ── Test 5: multi-chunk full flow ────────────────────────────────
// Child sends 3 KGP chunks (m=1, m=1, m=0).
// Parent reads each, only responds after final chunk.
// This simulates the full Zellij KGP handling path.

fn test_zellij_multi_chunk_full_flow() -> Result<String, String> {
    let pc = spawn_child_on_pty("write_three_chunks_then_await")?;
    let master_fd = pc.master_fd;

    // Read chunks one by one as they arrive
    let mut chunk_count = 0;
    let mut found_final = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(3);

    while std::time::Instant::now() < deadline && !found_final {
        let mut buf = [0u8; 4096];
        let n = blocking_read_timeout(master_fd, &mut buf, 500);
        if n <= 0 {
            continue;
        }
        chunk_count += 1;
        let data = &buf[..n as usize];
        eprintln!("    zellij read chunk {}: {} bytes", chunk_count, n);

        if scan_for_final_kgp_chunk(data) {
            found_final = true;
        }
    }

    if !found_final {
        return Err("never received final KGP chunk".into());
    }

    // Simulate Zellij processing: parse + render cycle + channel + writer thread
    std::thread::sleep(Duration::from_millis(33)); // render cycle

    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let writer_handle = std::thread::spawn(move || {
        if let Ok(data) = rx.recv_timeout(Duration::from_secs(2)) {
            write(master_fd, &data).ok();
            unsafe {
                libc::tcdrain(master_fd);
            }
        }
    });

    tx.send(APC_OK.to_vec())
        .map_err(|e| format!("send: {}", e))?;
    writer_handle
        .join()
        .map_err(|_| "writer panic".to_string())?;

    wait_child(pc.child, Duration::from_secs(3))
}

// ── Test 6: response arrives during child write ──────────────────
// Simulates race: child writes chunks slowly (50ms apart).
// Parent reads all chunks, waits for final, then responds.

fn test_zellij_response_during_child_write() -> Result<String, String> {
    let pc = spawn_child_on_pty("write_chunks_slowly_then_await")?;
    let master_fd = pc.master_fd;

    // Read chunks as they arrive (child writes with 50ms gaps)
    let mut chunk_count = 0;
    let mut found_final = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(3);

    while std::time::Instant::now() < deadline && !found_final {
        let mut buf = [0u8; 4096];
        let n = blocking_read_timeout(master_fd, &mut buf, 500);
        if n <= 0 {
            continue;
        }
        chunk_count += 1;
        let data = &buf[..n as usize];
        eprintln!("    read chunk {}: {} bytes", chunk_count, n);

        if scan_for_final_kgp_chunk(data) {
            found_final = true;
        }
    }

    if !found_final {
        return Err("never saw final chunk".into());
    }

    // Respond via channel + writer thread
    std::thread::sleep(Duration::from_millis(33));
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let writer_handle = std::thread::spawn(move || {
        if let Ok(data) = rx.recv_timeout(Duration::from_secs(2)) {
            write(master_fd, &data).ok();
            unsafe {
                libc::tcdrain(master_fd);
            }
        }
    });
    tx.send(APC_OK.to_vec())
        .map_err(|e| format!("send: {}", e))?;
    writer_handle
        .join()
        .map_err(|_| "writer panic".to_string())?;

    wait_child(pc.child, Duration::from_secs(3))
}

// ── Test 7: tcdrain simulation ───────────────────────────────────
// Zellij calls tcdrain() after writing — this blocks until all output
// has been transmitted. Test if tcdrain introduces measurable delay.

fn test_zellij_tcdrain_simulation() -> Result<String, String> {
    let pc = spawn_child_on_pty("write_final_chunk_then_await")?;
    let master_fd = pc.master_fd;

    let mut buf = [0u8; 4096];
    let _n = blocking_read_timeout(master_fd, &mut buf, 2000);

    let before = std::time::Instant::now();
    write(master_fd, APC_OK).map_err(|e| format!("write: {}", e))?;
    unsafe {
        libc::tcdrain(master_fd);
    }
    let elapsed = before.elapsed();
    eprintln!("    tcdrain took: {:?}", elapsed);

    wait_child(pc.child, Duration::from_secs(3))
}

// ── Test 8: large output before response ─────────────────────────
// Child writes a lot of output (simulating rendering/scrolling),
// then sends KGP chunk. Zellij must process all output before responding.
// Tests if PTY buffer backpressure or processing delay causes timeout.

fn test_zellij_large_output_before_response() -> Result<String, String> {
    let pc = spawn_child_on_pty("write_large_output_then_chunk_then_await")?;
    let master_fd = pc.master_fd;

    // Simulate Zellij reading and processing large output
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut total_bytes = 0usize;
    let mut found_final = false;

    while std::time::Instant::now() < deadline && !found_final {
        let mut buf = [0u8; 8192];
        let n = blocking_read_timeout(master_fd, &mut buf, 500);
        if n <= 0 {
            continue;
        }
        total_bytes += n as usize;
        if scan_for_final_kgp_chunk(&buf[..n as usize]) {
            found_final = true;
        }
    }

    eprintln!("    total bytes read before response: {}", total_bytes);

    if !found_final {
        return Err("never saw final chunk".into());
    }

    // Render cycle + channel + write
    std::thread::sleep(Duration::from_millis(33));
    write(master_fd, APC_OK).map_err(|e| format!("write: {}", e))?;
    unsafe {
        libc::tcdrain(master_fd);
    }

    wait_child(pc.child, Duration::from_secs(3))
}

// ── Test 9: tcdrain blocks writer thread, delaying APC response ──
// In Zellij, the pty_writer thread processes writes sequentially.
// Previously, ALL writes called tcdrain, so a prior large write (e.g.
// screen render output) could block the writer thread for >1s, delaying
// the APC response and causing kittage's "deadline has elapsed".
//
// With the fix: screen render output does NOT go through pty_writer at all
// (it goes to the client terminal via stdout). Only user input
// (write_to_pane_id, tcdrain=true) and KGP responses
// (write_to_pane_id_without_preprocessing, tcdrain=false) use pty_writer.
// This test verifies the APC response is delivered promptly even when
// other writes are queued ahead of it — all without tcdrain.

fn test_zellij_tcdrain_blocks_response() -> Result<String, String> {
    let pc = spawn_child_on_pty("write_final_chunk_then_await")?;
    let master_fd = pc.master_fd;

    // Read the child's KGP chunk
    let mut buf = [0u8; 4096];
    let _n = blocking_read_timeout(master_fd, &mut buf, 2000);

    // Simulate Zellij's pty_writer thread with a queue of writes.
    // Tuple: (bytes, should_tcdrain) — matches the fix in pty_writer.rs
    let (tx, rx) = mpsc::channel::<(Vec<u8>, bool)>();

    let writer_handle = std::thread::spawn(move || {
        // Process writes sequentially (like Zellij's pty_writer_main loop)
        while let Ok((data, should_tcdrain)) = rx.recv_timeout(Duration::from_secs(3)) {
            let before = std::time::Instant::now();
            write(master_fd, &data).ok();
            if should_tcdrain {
                unsafe {
                    libc::tcdrain(master_fd);
                }
            }
            let elapsed = before.elapsed();
            eprintln!(
                "    writer: wrote {} bytes, tcdrain={}, took {:?}",
                data.len(),
                should_tcdrain,
                elapsed
            );
        }
    });

    // In the fixed Zellij, large screen render output does NOT go through
    // pty_writer. Simulate a queued write without tcdrain (e.g. another
    // write_to_pane_id_without_preprocessing call ahead in the queue).
    let render_output = vec![b'X'; 64 * 1024]; // 64KB of data
    tx.send((render_output, false))
        .map_err(|e| format!("send render: {}", e))?;

    // Small delay: simulate render cycle processing time
    std::thread::sleep(Duration::from_millis(33));

    // Then: APC response is queued — also skips tcdrain (the fix!)
    tx.send((APC_OK.to_vec(), false))
        .map_err(|e| format!("send apc: {}", e))?;

    drop(tx); // close channel so writer thread exits after processing
    writer_handle
        .join()
        .map_err(|_| "writer panic".to_string())?;

    wait_child(pc.child, Duration::from_secs(3))
}

// ── Test 10: realistic Zellij flow with render writes ────────────
// Simulates the full realistic scenario with the tcdrain fix applied:
// 1. Child sends KGP chunks
// 2. Zellij reads and processes them
// 3. Zellij queues writes to pty_writer (without tcdrain for non-user-input)
// 4. Zellij queues APC response to pty_writer (without tcdrain)
// 5. Writer thread processes all writes quickly (no tcdrain blocking)
// 6. APC response is delivered within kittage's 1s timeout
//
// Key insight: screen render output goes to client terminal (stdout),
// NOT through pty_writer. Only user input and KGP responses use pty_writer.

fn test_zellij_render_write_then_response() -> Result<String, String> {
    let pc = spawn_child_on_pty("write_three_chunks_then_await")?;
    let master_fd = pc.master_fd;

    // Set up writer thread (like Zellij's pty_writer_main)
    // Tuple: (bytes, should_tcdrain) — matches the fix in pty_writer.rs
    let (tx, rx) = mpsc::channel::<(Vec<u8>, bool)>();
    let writer_handle = std::thread::spawn(move || {
        while let Ok((data, should_tcdrain)) = rx.recv_timeout(Duration::from_secs(5)) {
            let before = std::time::Instant::now();
            write(master_fd, &data).ok();
            if should_tcdrain {
                unsafe {
                    libc::tcdrain(master_fd);
                }
            }
            let elapsed = before.elapsed();
            eprintln!(
                "    writer: {} bytes, tcdrain={}, took {:?}",
                data.len(),
                should_tcdrain,
                elapsed
            );
        }
    });

    // Read chunks, processing each through simulated Zellij pipeline.
    let mut chunk_count = 0;
    let mut found_final = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(3);

    while std::time::Instant::now() < deadline && !found_final {
        let mut buf = [0u8; 4096];
        let n = blocking_read_timeout(master_fd, &mut buf, 500);
        if n <= 0 {
            continue;
        }
        chunk_count += 1;
        let data = &buf[..n as usize];
        eprintln!("    read chunk {}: {} bytes", chunk_count, n);

        // In the fixed Zellij, screen render output does NOT go through
        // pty_writer. Simulate other writes that may be queued (e.g.
        // write_to_pane_id_without_preprocessing) — these skip tcdrain.
        let other_output = vec![b'Y'; 16 * 1024]; // 16KB per frame
        tx.send((other_output, false))
            .map_err(|e| format!("send render: {}", e))?;

        if scan_for_final_kgp_chunk(data) {
            found_final = true;
        }
    }

    if !found_final {
        drop(tx);
        writer_handle.join().ok();
        return Err("never received final KGP chunk".into());
    }

    // Now queue the APC response — skips tcdrain (the fix!)
    std::thread::sleep(Duration::from_millis(33)); // render cycle
    tx.send((APC_OK.to_vec(), false))
        .map_err(|e| format!("send apc: {}", e))?;

    drop(tx);
    writer_handle
        .join()
        .map_err(|_| "writer panic".to_string())?;

    wait_child(pc.child, Duration::from_secs(3))
}

// ══════════════════════════════════════════════════════════════════
// Child process (kittage simulation)
// ══════════════════════════════════════════════════════════════════

async fn run_child() {
    let test_name = std::env::var("KGP_TEST_NAME").unwrap_or_default();

    match test_name.as_str() {
        "await_response" => {
            // Simply wait for APC response
            child_await_response().await;
        },
        "write_final_chunk_then_await" => {
            // Write a single final chunk (m=0), then await response
            child_write_stdout(b"\x1b_Gf=32,i=1,s=1,v=1,m=0,a=t;AAAA\x1b\\");
            tokio::time::sleep(Duration::from_millis(10)).await;
            child_await_response().await;
        },
        "write_three_chunks_then_await" => {
            // Write 3 chunks: m=1, m=1, m=0
            child_write_stdout(b"\x1b_Gf=32,i=1,s=1,v=1,m=1,a=t;AAAA\x1b\\");
            tokio::time::sleep(Duration::from_millis(10)).await;
            child_write_stdout(b"\x1b_Gm=1;BBBB\x1b\\");
            tokio::time::sleep(Duration::from_millis(10)).await;
            child_write_stdout(b"\x1b_Gm=0;CCCC\x1b\\");
            tokio::time::sleep(Duration::from_millis(10)).await;
            child_await_response().await;
        },
        "write_chunks_slowly_then_await" => {
            // Write chunks with larger delays (simulating real image data)
            child_write_stdout(b"\x1b_Gf=32,i=1,s=1,v=1,m=1,a=t;AAAA\x1b\\");
            tokio::time::sleep(Duration::from_millis(50)).await;
            child_write_stdout(b"\x1b_Gm=1;BBBB\x1b\\");
            tokio::time::sleep(Duration::from_millis(50)).await;
            child_write_stdout(b"\x1b_Gm=0;CCCC\x1b\\");
            tokio::time::sleep(Duration::from_millis(10)).await;
            child_await_response().await;
        },
        "write_large_output_then_chunk_then_await" => {
            // Write ~64KB of regular terminal output first
            let line = "X".repeat(80) + "\r\n";
            for _ in 0..800 {
                child_write_stdout(line.as_bytes());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            // Then send KGP final chunk
            child_write_stdout(b"\x1b_Gf=32,i=1,s=1,v=1,m=0,a=t;AAAA\x1b\\");
            tokio::time::sleep(Duration::from_millis(10)).await;
            child_await_response().await;
        },
        _ => {
            eprintln!("unknown child test: {}", test_name);
            std::process::exit(2);
        },
    }
}

fn child_write_stdout(data: &[u8]) {
    let fd = std::io::stdout().as_raw_fd();
    nix::unistd::write(fd, data).ok();
}

async fn child_await_response() {
    enable_raw_mode().unwrap();

    let result = tokio::time::timeout(Duration::from_secs(1), read_apc_response()).await;

    disable_raw_mode().unwrap();

    match result {
        Ok(Ok(buf)) => {
            eprintln!("OK: received APC payload: '{}'", buf);
            std::process::exit(0);
        },
        Ok(Err(e)) => {
            eprintln!("ERROR: {}", e);
            std::process::exit(1);
        },
        Err(_) => {
            eprintln!("TIMEOUT: no APC response received within 1s");
            std::process::exit(1);
        },
    }
}

/// Read an APC response using crossterm EventStream.
/// Mimics kittage's `read_esc_delimited_str_with_timeout` logic:
/// - Wait for ESC-flagged key event (Alt modifier) as start delimiter
/// - Accumulate key events into buffer
/// - Stop at next ESC-flagged key event (Alt modifier) as end delimiter
async fn read_apc_response() -> Result<String, String> {
    let mut stream = EventStream::new();
    let mut buf = String::new();
    let mut inside_apc = false;

    loop {
        let event = stream
            .next()
            .await
            .ok_or_else(|| "stream ended".to_string())?
            .map_err(|e| format!("stream error: {}", e))?;

        match event {
            Event::Key(KeyEvent {
                code,
                modifiers,
                kind: crossterm::event::KeyEventKind::Press,
                ..
            }) => {
                let is_alt = modifiers.contains(KeyModifiers::ALT);

                if !inside_apc {
                    if is_alt && code == KeyCode::Char('_') {
                        inside_apc = true;
                        continue;
                    }
                    continue;
                }

                if is_alt && code == KeyCode::Char('\\') {
                    return Ok(buf);
                }

                if let KeyCode::Char(c) = code {
                    buf.push(c);
                }
            },
            _ => {},
        }
    }
}
