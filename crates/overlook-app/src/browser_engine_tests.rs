use super::layout::{wanted_tiles, MIN_ZOOM};
use super::resources::{fetch_resource, public_ip, PublicResolver, ResourceWorkers, MAX_PENDING_RESOURCES};
use super::*;

#[test]
fn browser_discovery_finds_chromium_based_browsers() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let make = |rel: &str| {
        let path = root.path().join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    };
    let bin = root.path().join("bin");
    let path_var = Some(bin.clone().into_os_string());
    assert_eq!(find_browser(None, path_var.clone(), &[], &[]), None);
    let brave = make("bin/brave-browser");
    assert_eq!(find_browser(None, path_var.clone(), &[], &[]), Some(brave.clone()));
    let chromium = make("bin/chromium");
    assert_eq!(find_browser(None, path_var.clone(), &[], &[]), Some(chromium));
    assert_eq!(find_browser(Some(brave.clone().into_os_string()), path_var.clone(), &[], &[]), Some(brave));
    assert_eq!(find_browser(Some(root.path().join("nope").into_os_string()), path_var, &[], &[]), None);
    let apps = root.path().join("Applications");
    let bundle = make("Applications/Brave Browser.app/Contents/MacOS/Brave Browser");
    assert_eq!(find_browser(None, None, &[apps], &["Google Chrome", "Brave Browser"]), Some(bundle));
}

#[test]
fn browser_discovery_skips_relative_path_entries_and_non_executables() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let write = |rel: &str, mode: u32| {
        let path = root.path().join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        path
    };
    write("first/chromium", 0o644);
    let real = write("second/chromium", 0o755);
    let path_var = std::env::join_paths([root.path().join("first"), root.path().join("second")]).unwrap();
    assert_eq!(find_browser(None, Some(path_var), &[], &[]), Some(real.clone()));
    let relative = std::env::join_paths(["", ".", "second"]).unwrap();
    assert_eq!(find_browser(None, Some(relative), &[], &[]), None);
    assert_eq!(find_browser(Some("chromium".into()), None, &[], &[]), None);
    assert_eq!(find_browser(Some(root.path().join("first/chromium").into_os_string()), None, &[], &[]), None);
    assert_eq!(find_browser(Some(real.clone().into_os_string()), None, &[], &[]), Some(real));
    assert_eq!(find_browser(None, None, &[PathBuf::from("Applications")], &["Chromium"]), None);
}

#[test]
fn plain_text_mode_and_hidden_windows_pause_the_pool_independently() {
    let saved = (POOL_PAUSED.load(Ordering::Acquire), POOL_PLAIN_TEXT.load(Ordering::Acquire));
    set_prewarm(true);
    set_plain_text_only(false);
    assert!(!pool_paused());
    set_plain_text_only(true);
    assert!(pool_paused());
    set_prewarm(false);
    set_prewarm(true);
    assert!(pool_paused());
    set_prewarm(false);
    set_plain_text_only(false);
    assert!(pool_paused());
    set_prewarm(true);
    assert!(!pool_paused());
    POOL_PAUSED.store(saved.0, Ordering::Release);
    POOL_PLAIN_TEXT.store(saved.1, Ordering::Release);
}

#[test]
fn chromium_debugging_is_pipe_only_with_no_port_or_logging() {
    assert!(CHROMIUM_FLAGS.contains(&"--remote-debugging-pipe"));
    assert!(CHROMIUM_FLAGS.contains(&"--disable-crash-reporter"));
    assert!(CHROMIUM_FLAGS.contains(&"--password-store=basic"), "Chromium must not use the system keyring");
    #[cfg(target_os = "macos")]
    assert!(CHROMIUM_FLAGS.contains(&"--use-mock-keychain"));
    for flag in CHROMIUM_FLAGS {
        for forbidden in ["--remote-debugging-port", "--remote-debugging-address", "--remote-allow-origins", "--enable-logging", "--v=", "--vmodule", "--auto-open-devtools"] {
            assert!(!flag.starts_with(forbidden), "{flag}");
        }
    }
}

// Synthetic TLS only: this key and trust anchor are never used by production.
fn test_tls_config() -> ureq::tls::TlsConfig {
    ureq::tls::TlsConfig::builder()
        .root_certs(ureq::tls::RootCerts::Specific(vec![ureq::tls::Certificate::from_der(include_bytes!("../tests/fixtures/resource-test-cert.der"))].into()))
        .build()
}

fn tls_test_stream(socket: std::net::TcpStream) -> rustls::StreamOwned<rustls::ServerConnection, std::net::TcpStream> {
    let cert = rustls::pki_types::CertificateDer::from(include_bytes!("../tests/fixtures/resource-test-cert.der").to_vec());
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(include_bytes!("../tests/fixtures/resource-test-key.der").to_vec());
    let config = rustls::ServerConfig::builder().with_no_client_auth().with_single_cert(vec![cert], key.into()).unwrap();
    rustls::StreamOwned::new(rustls::ServerConnection::new(Arc::new(config)).unwrap(), socket)
}

const REPRO_HEIGHTS: &[u32] = &[1, 511, 512, 513, 514, 900, 1023, 1024, 1025];
const REPRO_SCALES: &[f64] = &[1.25, 1.5, 0.5, 2.0];

fn repro_fixed_document(height: u32) -> String {
    overlook_core::browser::prepare_document(&format!(
        "<div style='height:{height}px;background:#abcdef'></div>"
    )).html
}

fn repro_outlook_document() -> String {
    // Fictional authored mail only; substitute a synthetic CID as the mail
    // preparation layer does, before browser preparation. No mailbox access.
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(1, 1)
        .write_to(&mut png, image::ImageFormat::Png).unwrap();
    let mut jpeg = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(16, 16)
        .write_to(&mut jpeg, image::ImageFormat::Jpeg).unwrap();
    let source = format!(
        "<html><head><style>.MsoNormal{{margin:0;font:11pt Arial}} table{{border-collapse:collapse}}</style></head><body><p class=MsoNormal>Synthetic reply</p><table cellpadding=0 cellspacing=0><tr><td><img id=cid src='cid:synthetic-signature' width=1 height=1></td><td><b>Fictional Sender</b><br>Synthetic signature</td></tr></table><blockquote style='margin:16px;border-left:1px solid gray;padding-left:12px'>{}</blockquote></body></html>",
        "<p class=MsoNormal>Fictional quoted body, no personal or mailbox data.</p>".repeat(160)
    );
    let source = source.replace("cid:synthetic-signature", &format!("data:image/png;base64,{}", B64.encode(png.into_inner())));
    let source = source.replace("</td><td><b>", &format!("<img src='data:image/jpeg;base64,{}' width=16 height=16></td><td><b>", B64.encode(jpeg.into_inner())));
    let document = overlook_core::browser::prepare_document(&source);
    assert_eq!(document.remote_resources, 0);
    document.html
}

#[test]
#[ignore = "synthetic-only real Chromium tile boundary/DPR diagnostic"]
fn chromium_repro_tile_boundary_dimensions() {
    let mut failures = Vec::new();
    for &scale in REPRO_SCALES {
        for &height in REPRO_HEIGHTS {
            let mut actor = Actor::start(Arc::new(AtomicBool::new(false)), false).unwrap();
            actor.load(&repro_fixed_document(height), None).unwrap();
            actor.input(Input::Resize(760, 900, scale), &|_| {}).unwrap();
            actor.cdp.call("Page.stopScreencast", json!({})).unwrap();
            actor.refresh_layout(&|_| {}).unwrap();
            assert_eq!(actor.document_height, height);
            actor.input(Input::VisibleRange(0, height), &|_| {}).unwrap();
            let events = Mutex::new(Vec::new());
            while !actor.pending_tiles.is_empty() {
                let top = actor.pending_tiles.front().unwrap().top;
                if let Err(error) = actor.capture_next_tile(&|e| events.lock().unwrap().push(e)) {
                    let detail = format!("doc={height} dpr={scale} top={top} CSS-height={} capture: {error}", 512.min(height - top));
                    eprintln!("synthetic CAPTURE ERROR {detail}");
                    failures.push(detail);
                }
            }
            for event in events.into_inner().unwrap() {
                if let BrowserEvent::Tile { png, width, height: css_height, top, .. } = event {
                    match image::load_from_memory(&png) {
                        Ok(pixels) => {
                            eprintln!("synthetic doc={height} dpr={scale} top={top} CSS={width}x{css_height} PNG={}x{}", pixels.width(), pixels.height());
                            if pixels.width() == 0 || pixels.height() == 0 {
                                failures.push(format!("doc={height} dpr={scale} top={top}: zero decoded dimension"));
                            }
                        }
                        Err(error) => {
                            let ihdr = png.get(16..24).map(|b| (u32::from_be_bytes(b[..4].try_into().unwrap()), u32::from_be_bytes(b[4..].try_into().unwrap())));
                            let detail = format!("doc={height} dpr={scale} top={top} CSS={width}x{css_height} IHDR={ihdr:?}: {error}");
                            eprintln!("synthetic INVALID {detail}");
                            failures.push(detail);
                        }
                    }
                }
            }
            // Exercise the actor's periodic trusted measurement after capture.
            let deadline = Instant::now() + Duration::from_secs(1);
            while Instant::now() < deadline {
                let tick = (|| -> Result<()> {
                    actor.cdp.poll()?;
                    if actor.pump()? { actor.refresh_layout(&|_| {})?; }
                    actor.measure_height()?;
                    Ok(())
                })();
                if let Err(error) = tick {
                    failures.push(format!("doc={height} dpr={scale} post-tile: {error}"));
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
        }
    }
    assert!(failures.is_empty(), "synthetic repro failures:\n{}", failures.join("\n"));
}

#[test]
#[ignore = "Chromium timing diagnostic: cold launch vs warm pool"]
fn browser_warm_pool_first_tile_timing() {
    fn first_tile(handle: &BrowserHandle) -> Duration {
        let started = Instant::now();
        loop {
            for event in handle.drain_events() {
                match event {
                    BrowserEvent::Tile { .. } => return started.elapsed(),
                    BrowserEvent::Error(e) => panic!("{e}"),
                    _ => {}
                }
            }
            assert!(started.elapsed() < Duration::from_secs(15), "no tile");
            thread::sleep(Duration::from_millis(2));
        }
    }
    let doc = repro_outlook_document();
    let cold = BrowserHandle::new_sized(doc.clone(), false, None, Some((760, 1.25)));
    let cold_time = first_tile(&cold);
    drop(cold);
    prewarm();
    let deadline = Instant::now() + Duration::from_secs(10);
    while POOL.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "pool never filled");
        thread::sleep(Duration::from_millis(10));
    }
    let warm = BrowserHandle::new_sized(doc, false, None, Some((760, 1.25)));
    let warm_time = first_tile(&warm);
    eprintln!("first tile: cold {cold_time:?}, warm {warm_time:?}");
    // Leave no process behind for diagnostics that count them.
    drop(warm);
    POOL_PAUSED.store(true, Ordering::Release);
    let deadline = Instant::now() + Duration::from_secs(10);
    while WORKERS.load(Ordering::Acquire) != 0 {
        while let Some(w) = take_warm(0) {
            drop(w);
        }
        assert!(Instant::now() < deadline, "warm process did not retire");
        thread::sleep(Duration::from_millis(25));
    }
    assert!(warm_time < cold_time, "a warm process must paint sooner than a cold launch");
}

#[test]
#[ignore = "synthetic-only production BrowserHandle post-render diagnostic"]
fn chromium_repro_handle_post_render() {
    let mut failures = Vec::new();
    for &scale in REPRO_SCALES {
        let documents = REPRO_HEIGHTS.iter().map(|&h| (format!("height={h}"), repro_fixed_document(h)))
            .chain(std::iter::once(("Outlook-like CID/data signature + long quote".into(), repro_outlook_document())));
        for (label, html) in documents {
            let handle = BrowserHandle::new(html, false, None);
            handle.resize(760, 900, scale);
            handle.visible_range(0, 100_000);
            let started = Instant::now();
            // A 1px tail can hang for COMMAND_TIMEOUT after earlier tiles.
            // Keep draining beyond that timeout for the suspect cases;
            // all others still receive a full 1s post-first-tile window.
            let observation = if scale == 0.5 && matches!(label.as_str(), "height=513" | "height=1025") {
                COMMAND_TIMEOUT + Duration::from_secs(1)
            } else { Duration::from_secs(1) };
            let mut first_tile = None;
            let mut tiles = 0;
            let mut layouts = Vec::new();
            loop {
                // Use the public event API, never inspect worker mailboxes.
                for event in handle.drain_events() {
                    match event {
                        BrowserEvent::Layout { height, .. } => layouts.push(height),
                        BrowserEvent::Tile { png, top, height, .. } => {
                            first_tile.get_or_insert_with(Instant::now);
                            tiles += 1;
                            if let Err(error) = image::load_from_memory(&png) {
                                failures.push(format!("{label} dpr={scale} top={top} CSS-height={height}: {error}"));
                            }
                        }
                        BrowserEvent::Error(error) => failures.push(format!("{label} dpr={scale} Error {} Tile: {error}", if first_tile.is_some() { "after" } else { "before" })),
                        _ => {}
                    }
                }
                if first_tile.is_some_and(|t: Instant| t.elapsed() >= observation) { break; }
                if started.elapsed() > Duration::from_secs(15) {
                    failures.push(format!("{label} dpr={scale}: no Tile within 15s"));
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            eprintln!("synthetic handle {label} dpr={scale}: tiles={tiles} layouts={layouts:?}; observed {}", if first_tile.is_some() { "through post-Tile window (at least 1s)" } else { "15s without Tile" });
            drop(handle);
        }
    }
    assert!(failures.is_empty(), "synthetic handle failures:\n{}", failures.join("\n"));
}

#[test]
#[ignore = "synthetic-only prepared Outlook-like inline-image/layout diagnostic"]
fn chromium_repro_prepared_inline_image_layout() {
    for &scale in REPRO_SCALES {
        let mut actor = Actor::start(Arc::new(AtomicBool::new(false)), false).unwrap();
        actor.load(&repro_outlook_document(), None).unwrap();
        actor.input(Input::Resize(760, 900, scale), &|_| {}).unwrap();
        actor.refresh_layout(&|_| {}).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut states = Vec::new();
        while Instant::now() < deadline {
            actor.cdp.poll().unwrap();
            if actor.pump().unwrap() { actor.refresh_layout(&|_| {}).unwrap(); }
            actor.capture_next_tile(&|event| {
                if let BrowserEvent::Tile { png, .. } = event {
                    image::load_from_memory(&png).unwrap();
                }
            }).unwrap();
            let height = actor.measure_height().unwrap();
            let image = actor.cdp.eval("(()=>{const i=document.getElementById('cid');return [i.complete,i.naturalWidth,i.naturalHeight]})()".into()).unwrap();
            let state = (height, image);
            if states.last() != Some(&state) { states.push(state); }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(states.last().unwrap().1, json!([true, 1, 1]));
        assert_eq!(actor.resource_pending, 0);
        eprintln!("synthetic prepared inline image dpr={scale} layout/image states={states:?}");
    }
}

// Read only process metadata for descendants of this synthetic test binary.
fn synthetic_thread_counts() {
    let mut rows = Vec::new();
    for entry in fs::read_dir("/proc").unwrap().flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else { continue };
        let Ok(status) = fs::read_to_string(entry.path().join("status")) else { continue };
        let number = |key: &str| status.lines().find_map(|l| l.strip_prefix(key)?.trim().parse::<u32>().ok()).unwrap_or(0);
        rows.push((pid, number("PPid:"), number("Threads:")));
    }
    let mut owned = vec![std::process::id()];
    loop {
        let next: Vec<_> = rows.iter().filter(|(pid, parent, _)| owned.contains(parent) && !owned.contains(pid)).map(|r| r.0).collect();
        if next.is_empty() { break; }
        owned.extend(next);
    }
    let counts: Vec<_> = rows.into_iter().filter(|r| owned.contains(&r.0)).collect();
    eprintln!("synthetic own tree (pid,ppid,threads)={counts:?}; total threads={}", counts.iter().map(|r| r.2).sum::<u32>());
}

#[test]
#[ignore = "synthetic-only 4 live BrowserHandles, unique stderr files; run alone"]
fn chromium_repro_concurrent_replace_stderr() {
    use std::os::unix::fs::DirBuilderExt;
    assert_eq!(WORKERS.load(Ordering::Acquire), 0, "run this diagnostic alone");
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp");
    fs::create_dir_all(&root).unwrap();
    let dir = root.join(format!("synthetic-chromium-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) { SYNTHETIC_STDERR.with(|p| *p.borrow_mut() = None); }
    }
    let _reset = Reset;
    SYNTHETIC_STDERR.with(|p| *p.borrow_mut() = Some(dir.clone()));
    eprintln!("synthetic artifacts={} TMPDIR={:?}", dir.display(), std::env::temp_dir());
    let mut failures = Vec::new();
    for simultaneous in [false, true] {
        let count = if simultaneous { 4 } else { 1 };
        let mut handles: Vec<BrowserHandle> = Vec::new();
        for round in 0..4 {
            // Drop all old handles then immediately replace, matching asynchronous GUI teardown.
            handles.clear();
            for i in 0..count {
                let h = BrowserHandle::new(repro_outlook_document(), false, (round % 2 == 1).then_some(0x17242C));
                h.resize(if i % 2 == 0 { 760 } else { 1200 }, 900, if i % 2 == 0 { 1.25 } else { 2.0 });
                h.visible_range(0, 1800);
                handles.push(h);
            }
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut tiles = vec![0; count];
            let mut decoded = 0;
            let mut tick = 0;
            while Instant::now() < deadline {
                for (i, h) in handles.iter().enumerate() {
                    for event in h.drain_events() {
                        match event {
                            BrowserEvent::Tile { png, left, top, revision, .. } => {
                                tiles[i] += 1;
                                if let Err(e) = image::load_from_memory(&png) { failures.push(format!("invalid synthetic tile: {e}")); } else { decoded += 1; }
                                h.forget_tile(TileKey { left, top }, revision);
                            }
                            BrowserEvent::Error(e) => failures.push(format!("simultaneous={simultaneous} round={round} actor={i}: {e}")),
                            _ => {}
                        }
                    }
                    if tick % 20 == 0 {
                        let alternate = (tick / 20 + i) % 2 == 0;
                        h.resize(if alternate { 760 } else { 1200 }, 900, if alternate { 1.25 } else { 2.0 });
                        let top = ((tick / 20) % 5 * 512) as u32;
                        h.visible_range(top, top + 1800);
                        h.mouse("mouseMoved", 90., top as f64 + 40., "none", 0, 0);
                    }
                }
                tick += 1;
                if tick == 100 { synthetic_thread_counts(); }
                if tick >= 300 && tiles.iter().all(|n| *n > 0) { break; }
                thread::sleep(Duration::from_millis(20));
            }
            eprintln!("synthetic simultaneous={simultaneous} round={round} tiles={tiles:?} decoded={decoded}");
            if tiles.contains(&0) { failures.push(format!("simultaneous={simultaneous} round={round}: missing tiles {tiles:?}")); }
        }
        drop(handles);
        let deadline = Instant::now() + Duration::from_secs(15);
        while WORKERS.load(Ordering::Acquire) != 0 && Instant::now() < deadline { thread::sleep(Duration::from_millis(25)); }
        assert_eq!(WORKERS.load(Ordering::Acquire), 0, "synthetic actors did not retire");
    }
    for entry in fs::read_dir(&dir).unwrap().flatten() {
        let text = fs::read_to_string(entry.path()).unwrap();
        for line in text.lines().filter(|l| l.contains("FATAL") || l.contains("Check failed") || l.contains("pthread_create") || l.contains("zygote") || l.contains("sandbox") || l.contains("GPU")) {
            eprintln!("synthetic {}: {line}", entry.file_name().to_string_lossy());
        }
        if text.contains("FATAL") || text.contains("Check failed") { failures.push(format!("fatal/check in {}", entry.path().display())); }
    }
    assert!(failures.is_empty(), "synthetic failures:\n{}", failures.join("\n"));
}

#[test]
#[ignore = "runs real sandboxed Chromium with fictional text only"]
fn browser_drag_selection_survives_tile_capture() {
    for (button, top) in [("none", 0), ("left", 0), ("none", 1100), ("left", 1100)] {
        let mut actor = Actor::start(Arc::new(AtomicBool::new(false)), false).unwrap();
        actor.load(&format!("<style>body{{margin:0;font:20px monospace}}p{{margin:0}}</style><div style='height:{top}px'></div><p>Synthetic selectable text for copying café 日本語</p>"), None).unwrap();
        actor.input(Input::Resize(800, 900, 1.), &|_| {}).unwrap();
        actor.input(Input::VisibleRange(top, top + 512), &|_| {}).unwrap();
        let y = f64::from(top) + 12.;
        actor.input(Input::Mouse("mousePressed".into(), 2., y, "left".into(), 1, 1), &|_| {}).unwrap();
        for x in [40., 80., 120., 160., 200.] {
            actor.input(Input::Mouse("mouseMoved".into(), x, y, button.into(), 1, 0), &|_| {}).unwrap();
            actor.refresh_layout(&|_| {}).unwrap();
            actor.capture_next_tile(&|_| {}).unwrap();
        }
        actor.input(Input::Mouse("mouseReleased".into(), 200., y, "left".into(), 0, 1), &|_| {}).unwrap();
        let selected = actor.cdp.eval("String(getSelection())".into()).unwrap();
        assert!(selected.as_str().unwrap().contains("Synthetic"), "button={button}: {selected}");
    }
}

#[test]
fn wheel_bursts_are_coalesced_without_reordering_buttons() {
    let handle = BrowserHandle(Arc::new(Inner {
        commands: Mutex::new(VecDeque::new()),
        events: Mutex::new(VecDeque::new()),
        waker: Mutex::new(None),
        wake: None,
        stop: Arc::new(AtomicBool::new(false)),
    }));
    for _ in 0..100 {
        handle.scroll(12., 20., 0., 2.);
    }
    handle.mouse("mousePressed", 12., 20., "left", 1, 1);
    handle.scroll(12., 20., 0., 5.);
    let queue = handle.0.commands.lock().unwrap();
    assert_eq!(queue.len(), 3);
    assert!(matches!(queue[0], Input::Scroll(_, _, 0., 200.)));
    assert!(matches!(queue[1], Input::Mouse(..)));
    assert!(matches!(queue[2], Input::Scroll(_, _, 0., 5.)));
}

#[test]
#[ignore = "fetches a public benign HTTPS image with real sandboxed Chromium"]
fn chromium_remote_image_consent() {
    let url = "https://httpbin.org/image/png";
    let document =
        overlook_core::browser::prepare_document(&format!("<img id=probe src='{url}'>"));
    assert!(
        document.html.contains(url),
        "preparation stripped image URL"
    );
    for allowed in [false, true] {
        let mut actor = Actor::start(Arc::new(AtomicBool::new(false)), allowed).unwrap();
        if allowed {
            let (mime, bytes) = fetch_resource(&actor.agent, url, "Image").unwrap();
            assert_eq!(mime, "image/png");
            assert!(image::load_from_memory(&bytes).unwrap().width() > 0);
        }
        actor.load(&document.html, None).unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            actor.cdp.poll().unwrap();
            actor.pump().unwrap();
            let state = actor.cdp.eval("(()=>{const i=document.getElementById('probe');return [i.complete,i.naturalWidth]})()".into()).unwrap();
            if state[0] == true && actor.requests > 0 {
                assert_eq!(
                    state[1].as_u64().unwrap() > 0,
                    allowed,
                    "image state {state}, allowed={allowed}, failed={}",
                    actor.resource_failed
                );
                assert_eq!(actor.resource_bytes > 0, allowed);
                break;
            }
            assert!(Instant::now() < deadline, "image did not settle: {state}");
            thread::sleep(Duration::from_millis(10));
        }
    }
}

// The resolver override is test-only: no production path can map a public
// hostname to loopback. This exercises the real HTTP/MIME/body handling.
#[derive(Debug)]
struct ControlledResolver(std::net::SocketAddr);
impl ureq::unversioned::resolver::Resolver for ControlledResolver {
    fn resolve(
        &self,
        _: &ureq::http::Uri,
        _: &ureq::config::Config,
        _: ureq::unversioned::transport::NextTimeout,
    ) -> std::result::Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error>
    {
        let mut addresses = self.empty();
        addresses.push(self.0);
        Ok(addresses)
    }
}

#[test]
#[ignore = "runs real sandboxed Chromium with a controlled anonymous resource server"]
fn chromium_controlled_redirect_consent() {
    use std::net::TcpListener;
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = server.local_addr().unwrap();
    server.set_nonblocking(true).unwrap();
    let server_stop = Arc::new(AtomicBool::new(false));
    let serving_stop = server_stop.clone();
    let hits = Arc::new(AtomicUsize::new(0));
    let serving_hits = hits.clone();
    let serving = thread::spawn(move || {
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(2, 2)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        while !serving_stop.load(Ordering::Acquire) {
            let (socket, _) = match server.accept() {
                Ok(s) => s,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(e) => panic!("controlled accept: {e}"),
            };
            socket
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            let mut socket = tls_test_stream(socket);
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                socket.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
                assert!(request.len() < 16384);
            }
            let request = String::from_utf8(request).unwrap().to_ascii_lowercase();
            for header in [
                "cookie:",
                "authorization:",
                "proxy-authorization:",
                "referer:",
            ] {
                assert!(!request.contains(header));
            }
            serving_hits.fetch_add(1, Ordering::Relaxed);
            let (status, extra, body) = if request.starts_with("get /public ") {
                // A slow resource must not stall DOM/input work on the actor.
                thread::sleep(Duration::from_millis(800));
                (
                    "302 Found",
                    "Location: //cdn.synthetic.example/final\r\nSet-Cookie: ignored=1\r\n",
                    &b""[..],
                )
            } else if request.starts_with("get /private ") {
                (
                    "302 Found",
                    "Location: http://127.0.0.1/never\r\n",
                    &b""[..],
                )
            } else {
                assert!(
                    request.starts_with("get /final "),
                    "private target reached server"
                );
                ("200 OK", "", png.get_ref().as_slice())
            };
            write!(socket, "HTTP/1.1 {status}\r\nContent-Type: image/png\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
            socket.write_all(body).unwrap();
        }
    });
    for allowed in [false, true] {
        let stop = Arc::new(AtomicBool::new(false));
        let mut actor = Actor::start(stop.clone(), allowed).unwrap();
        let config = ureq::Agent::config_builder()
            .proxy(None)
            .tls_config(test_tls_config())
            .max_redirects(0)
            .max_idle_connections(0)
            .timeout_global(Some(Duration::from_secs(4)))
            .build();
        let agent = ureq::Agent::with_parts(
            config,
            ureq::unversioned::transport::DefaultConnector::default(),
            ControlledResolver(address),
        );
        actor.resources = ResourceWorkers::new(agent, stop);
        let started = Instant::now();
        actor.load("<img id=public src='https://synthetic.example/public'><img id=private src='https://synthetic.example/private'>", None).unwrap();
        actor.cdp.poll().unwrap();
        actor.pump().unwrap();
        assert_eq!(actor.cdp.eval("document.images.length".into()).unwrap(), 2);
        assert!(
            started.elapsed() < Duration::from_millis(600),
            "actor blocked on resource network"
        );
        assert!(actor.resource_pending <= MAX_PENDING_RESOURCES);
        if !allowed {
            assert_eq!(actor.resource_pending, 0);
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            actor.cdp.poll().unwrap();
            let pending = actor.resource_pending;
            let dirty = actor.pump().unwrap();
            if actor.resource_pending < pending {
                assert!(dirty);
            }
            let state = actor.cdp.eval("(()=>{const a=document.getElementById('public'),b=document.getElementById('private');return [a.complete,b.complete,a.naturalWidth,b.naturalWidth]})()".into()).unwrap();
            if state[0] == true && state[1] == true && actor.requests >= 2 {
                assert_eq!(state[2].as_u64().unwrap(), if allowed { 2 } else { 0 });
                assert_eq!(state[3], 0);
                assert_eq!(hits.load(Ordering::Relaxed), if allowed { 3 } else { 0 });
                break;
            }
            assert!(Instant::now() < deadline, "images did not settle: {state}");
            thread::sleep(Duration::from_millis(10));
        }
    }
    server_stop.store(true, Ordering::Release);
    serving.join().unwrap();
}

#[test]
#[ignore = "runs real sandboxed Chromium with a controlled anonymous resource server"]
fn chromium_enable_remote_loads_many_images_in_parallel_and_dedups() {
    use std::net::TcpListener;
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = server.local_addr().unwrap();
    server.set_nonblocking(true).unwrap();
    let server_stop = Arc::new(AtomicBool::new(false));
    let serving_stop = server_stop.clone();
    let hits = Arc::new(AtomicUsize::new(0));
    let serving_hits = hits.clone();
    let serving = thread::spawn(move || {
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(4, 4)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let png_bytes = Arc::new(png.into_inner());
        let mut handlers = Vec::new();
        while !serving_stop.load(Ordering::Acquire) {
            let (socket, _) = match server.accept() {
                Ok(s) => s,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(2));
                    continue;
                }
                Err(e) => panic!("accept: {e}"),
            };
            let png_bytes = png_bytes.clone();
            let serving_hits = serving_hits.clone();
            handlers.push(thread::spawn(move || {
                socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut socket = tls_test_stream(socket);
                // Handle multiple requests over one keep-alive connection.
                loop {
                    let mut request = Vec::new();
                    let mut eof = false;
                    while !request.ends_with(b"\r\n\r\n") {
                        let mut byte = [0];
                        match socket.read(&mut byte) {
                            Ok(0) => {
                                eof = true;
                                break;
                            }
                            Ok(_) => request.push(byte[0]),
                            Err(_) => {
                                eof = true;
                                break;
                            }
                        }
                    }
                    if eof || request.is_empty() {
                        break;
                    }
                    serving_hits.fetch_add(1, Ordering::Relaxed);
                    // Simulate 150ms network latency per image: 12 unique images across
                    // 8 workers should finish in ~300-450ms (vs ~900ms+ with 2 workers,
                    // and previously images #5..#12 were hard-failed!).
                    thread::sleep(Duration::from_millis(150));
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
                        png_bytes.len()
                    );
                    if socket.write_all(header.as_bytes()).is_err() || socket.write_all(&png_bytes).is_err() {
                        break;
                    }
                }
            }));
        }
        for h in handlers {
            let _ = h.join();
        }
    });

    let stop = Arc::new(AtomicBool::new(false));
    let mut actor = Actor::start(stop.clone(), false).unwrap();
    let config = ureq::Agent::config_builder()
        .proxy(None)
        .tls_config(test_tls_config())
        .max_redirects(0)
        .max_idle_connections(16)
        .max_idle_connections_per_host(8)
        .timeout_global(Some(Duration::from_secs(4)))
        .build();
    let agent = ureq::Agent::with_parts(
        config,
        ureq::unversioned::transport::DefaultConnector::default(),
        ControlledResolver(address),
    );
    actor.resources = ResourceWorkers::new(agent, stop);

    // 12 unique images + 4 duplicate URLs = 16 <img> elements (exceeds old MAX_PENDING_RESOURCES=4).
    let mut html = String::new();
    for i in 0..12 {
        html.push_str(&format!("<img class='pic' src='https://cdn.synthetic.example/img{i}.png'>"));
    }
    for i in 0..4 {
        html.push_str(&format!("<img class='pic' src='https://cdn.synthetic.example/img{i}.png'>"));
    }

    // First load with allow_remote = false: all 16 blocked, 0 server hits.
    actor.load(&html, None).unwrap();
    let block_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        actor.cdp.poll().unwrap();
        actor.pump().unwrap();
        let loaded = actor.cdp.eval("Array.from(document.images).filter(i => i.complete).length".into()).unwrap();
        if loaded == 16 {
            break;
        }
        assert!(Instant::now() < block_deadline);
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(hits.load(Ordering::Relaxed), 0);

    // Now flip remote content IN-PLACE via EnableRemote (no Chromium restart!).
    let started = Instant::now();
    actor.input(Input::EnableRemote, &|_| {}).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        actor.cdp.poll().unwrap();
        actor.pump().unwrap();
        let loaded = actor
            .cdp
            .eval("Array.from(document.images).filter(i => i.complete && i.naturalWidth === 4).length".into())
            .unwrap();
        if loaded == 16 && !actor.has_pending_resources() {
            break;
        }
        assert!(Instant::now() < deadline, "all 16 images should load, got {loaded}");
        thread::sleep(Duration::from_millis(5));
    }
    let elapsed = started.elapsed();
    eprintln!("in-place EnableRemote for 16 images (12 unique @ 150ms each): {elapsed:?}, server hits={}", hits.load(Ordering::Relaxed));
    assert_eq!(hits.load(Ordering::Relaxed), 12, "4 duplicate URLs must be deduplicated");
    assert!(elapsed < Duration::from_secs(2), "parallel 8-worker loading should finish fast: {elapsed:?}");

    server_stop.store(true, Ordering::Release);
    drop(actor);
    serving.join().unwrap();
}

#[test]
fn resource_fetch_is_anonymous_and_gated() {
    use std::net::TcpListener;
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = server.local_addr().unwrap();
    let serving = thread::spawn(move || {
        for (path, status, mime, extra) in [
            (
                "/image?synthetic=1",
                "200 OK",
                "image/png",
                "Set-Cookie: secret=never-send\r\n",
            ),
            (
                "/image?synthetic=1",
                "302 Found",
                "image/png",
                "Location: /relative\r\nSet-Cookie: secret=never-send\r\n",
            ),
            (
                "/relative",
                "307 Temporary Redirect",
                "image/png",
                "Location: //cdn.synthetic.example/final\r\n",
            ),
            ("/final", "200 OK", "image/png", ""),
            (
                "/image?synthetic=1",
                "302 Found",
                "image/png",
                "Location: http://127.0.0.1/private\r\n",
            ),
            (
                "/image?synthetic=1",
                "401 Unauthorized",
                "image/png",
                "WWW-Authenticate: Basic realm=probe\r\n",
            ),
            ("/image?synthetic=1", "200 OK", "text/html", ""),
            (
                "/image?synthetic=1",
                "302 Found",
                "image/png",
                "Location: /image?synthetic=1\r\n",
            ),
            (
                "/image?synthetic=1",
                "302 Found",
                "image/png",
                "Location: /hop1\r\n",
            ),
            ("/hop1", "302 Found", "image/png", "Location: /hop2\r\n"),
            ("/hop2", "302 Found", "image/png", "Location: /hop3\r\n"),
            ("/hop3", "302 Found", "image/png", "Location: /hop4\r\n"),
            ("/hop4", "302 Found", "image/png", "Location: /hop5\r\n"),
            ("/hop5", "302 Found", "image/png", "Location: /never\r\n"),
            (
                "/image?synthetic=1",
                "302 Found",
                "image/png",
                "Location: file:///tmp/never\r\n",
            ),
            (
                "/image?synthetic=1",
                "302 Found",
                "image/png",
                "Location: https://user:pass@synthetic.example/never\r\n",
            ),
            (
                "/image?synthetic=1",
                "302 Found",
                "image/png",
                "Location: https://synthetic.example:8080/never\r\n",
            ),
        ] {
            let (socket, _) = server.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(4)))
                .unwrap();
            let mut socket = tls_test_stream(socket);
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                socket.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            let request = String::from_utf8(request).unwrap().to_ascii_lowercase();
            assert!(request.starts_with(&format!("get {path} http/1.1\r\n")));
            for header in [
                "cookie:",
                "authorization:",
                "proxy-authorization:",
                "referer:",
            ] {
                assert!(!request.contains(header), "unexpected identifying header");
            }
            write!(socket, "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\n{extra}Content-Length: 5\r\nConnection: close\r\n\r\nprobe").unwrap();
        }
    });
    let config = ureq::Agent::config_builder()
        .proxy(None)
            .tls_config(test_tls_config())
        .max_redirects(0)
        .max_idle_connections(0)
        .timeout_global(Some(Duration::from_secs(4)))
        .build();
    let agent = ureq::Agent::with_parts(
        config,
        ureq::unversioned::transport::DefaultConnector::default(),
        ControlledResolver(address),
    );
    let url = "https://synthetic.example/image?synthetic=1";
    for _ in 0..2 {
        assert_eq!(
            fetch_resource(&agent, url, "Image").unwrap(),
            ("image/png".into(), b"probe".to_vec())
        );
    }
    for _ in 0..8 {
        assert!(fetch_resource(&agent, url, "Image").is_err());
    }
    for url in [
        "file:///tmp/image",
        "http://synthetic.example/plaintext",
        "https://user:pass@synthetic.example/image",
        "https://synthetic.example:8080/image",
        "http://10.0.0.1/image",
        "http://[::1]/image",
    ] {
        assert!(fetch_resource(&agent, url, "Image").is_err());
    }
    serving.join().unwrap();
    let config = ureq::Agent::config_builder().proxy(None).build();
    let agent = ureq::Agent::with_parts(
        config,
        ureq::unversioned::transport::DefaultConnector::default(),
        PublicResolver,
    );
    assert!(fetch_resource(&agent, "http://127.0.0.1/image", "Image").is_err());
    assert!(fetch_resource(&agent, "http://[::1]/image", "Image").is_err());
}

#[test]
fn tile_queue_preserves_offsets_and_revisions() {
    let inner = Inner {
        commands: Mutex::new(VecDeque::new()),
        events: Mutex::new(VecDeque::new()),
        waker: Mutex::new(None),
        wake: None,
        stop: Arc::new(AtomicBool::new(false)),
    };
    for (left, width, top, revision) in [(0, 1024, 0, 1), (0, 1024, 512, 1), (0, 1024, 0, 1), (1024, 276, 0, 1)] {
        push_event(&inner, BrowserEvent::Tile { png: vec![], view_width: 470, left, width, height: 512, top, revision });
    }
    assert_eq!(inner.events.lock().unwrap().len(), 3);
    push_event(&inner, BrowserEvent::TileInvalidate { revision: 2 });
    assert_eq!(inner.events.lock().unwrap().len(), 1);
    let handle = BrowserHandle(Arc::new(inner));
    handle.visible_range(0, 900);
    handle.visible_range(4096, 4996);
    assert!(matches!(handle.0.commands.lock().unwrap().as_slices().0, [Input::VisibleRange(4096, 4996)]));
}

#[test]
fn network_and_link_policy() {
    for ip in [
        "127.0.0.1",
        "10.1.2.3",
        "169.254.169.254",
        "100.64.0.1",
        "::1",
        "::ffff:127.0.0.1",
        "fc00::1",
    ] {
        assert!(!public_ip(ip.parse().unwrap()));
    }
    assert!(public_ip("8.8.8.8".parse().unwrap()));
    assert!(!safe_link("javascript:alert(1)"));
    assert!(!safe_link("file:///tmp/mail"));
    assert!(safe_link("https://example.org/"));
}
/// Requires installed Chromium and working unprivileged sandbox support.
#[test]
#[ignore = "runs real sandboxed /usr/bin/chromium"]
fn chromium_private_pipe_live_dom() {
    let stop = Arc::new(AtomicBool::new(false));
    let mut actor = Actor::start(stop, false).unwrap();
    let profile = actor.cdp.profile.path().to_path_buf();
    let pid = actor.cdp.child.id();
    // Prove host evaluation still works while an actual (not sanitized)
    // inline script, even without CSP, cannot execute.
    let tree = actor.cdp.call("Page.getFrameTree", json!({})).unwrap();
    actor
        .cdp
        .call(
            "Page.setDocumentContent",
            json!({
                "frameId":tree["frameTree"]["frame"]["id"],
                "html":"<script>globalThis.untrustedRan=true</script><p>probe</p>"
            }),
        )
        .unwrap();
    assert!(actor
        .cdp
        .eval("globalThis.untrustedRan || null".into())
        .unwrap()
        .is_null());
    actor.load(r#"<style>#proof{color:rgb(12, 34, 56);height:1200px}</style><div id=proof>synthetic selectable text</div><script>document.body.dataset.pwned='yes'</script><a href='https://example.org/'>link</a><iframe src='file:///etc/passwd'></iframe>"#, None).unwrap();
    assert_eq!(
        actor
            .cdp
            .eval("getComputedStyle(document.getElementById('proof')).color".into())
            .unwrap(),
        "rgb(12, 34, 56)"
    );
    assert!(actor
        .cdp
        .eval("document.body.dataset.pwned || null".into())
        .unwrap()
        .is_null());
    assert_eq!(
        actor
            .cdp
            .eval("document.querySelectorAll('iframe,script').length".into())
            .unwrap(),
        0
    );
    let (png, w, h) = actor.frame().unwrap();
    assert!(!png.is_empty());
    assert_eq!((w, h), (800, 900));
    actor.select_all().unwrap();
    let events = Mutex::new(Vec::new());
    actor
        .selection(&|e| events.lock().unwrap().push(e))
        .unwrap();
    assert!(
        matches!(&events.lock().unwrap()[0], BrowserEvent::Selection(s) if s.contains("synthetic selectable text"))
    );
    // Native wheels never move Chromium; host-gated input remains live.
    actor
        .input(Input::Scroll(30.0, 30.0, 0.0, 600.0), &|_| {})
        .unwrap();
    thread::sleep(Duration::from_millis(150));
    assert_eq!(actor.cdp.eval("scrollY".into()).unwrap(), 0);
    actor.load("<style>a{display:block;height:30px}</style><a href='https://example.org/'>synthetic link</a><svg><a href='https://example.org/'><set attributeName='href' to='file:///etc/passwd'/></a></svg><link rel=stylesheet href='https://example.invalid/probe.css'>", Some(0x17242C)).unwrap();
    actor.input(Input::Resize(320, 900, 2.0), &|_| {}).unwrap();
    let (_, w, h) = actor.frame().unwrap();
    assert_eq!(w, 320);
    assert_eq!(h, 900);
    assert_eq!(
        actor
            .cdp
            .eval("document.querySelectorAll('set').length".into())
            .unwrap(),
        0
    );
    let links = Mutex::new(Vec::new());
    let emit = |e| links.lock().unwrap().push(e);
    actor
        .input(
            Input::Mouse("mouseReleased".into(), 15.0, 15.0, "left".into(), 0, 1),
            &emit,
        )
        .unwrap();
    assert!(!links
        .lock()
        .unwrap()
        .iter()
        .any(|e| matches!(e, BrowserEvent::Link(_))));
    actor
        .input(
            Input::Mouse("mousePressed".into(), 15.0, 15.0, "left".into(), 1, 1),
            &emit,
        )
        .unwrap();
    actor
        .input(
            Input::Mouse("mouseReleased".into(), 15.0, 15.0, "left".into(), 0, 1),
            &emit,
        )
        .unwrap();
    assert!(links
        .lock()
        .unwrap()
        .iter()
        .any(|e| matches!(e, BrowserEvent::Link(s) if s == "https://example.org/")));
    for _ in 0..50 {
        actor.cdp.poll().unwrap();
        actor.pump().unwrap();
        if actor.requests > 0 {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(actor.requests > 0); // remote stylesheet was intercepted/denied
    drop(actor);
    assert!(!profile.exists());
    assert_eq!(unsafe { libc::kill(pid as i32, 0) }, -1);
}

#[test]
#[ignore = "runs real sandboxed Chromium"]
fn chromium_shrinks_wide_documents_to_fit() {
    let mut actor = Actor::start(Arc::new(AtomicBool::new(false)), false).unwrap();
    actor.load("<style>body{margin:0}</style><table style='width:700px;border-collapse:collapse'><tr><td style='height:1000px;padding:0;background:red'>wide</td></tr></table><a href='https://example.org/fit' style='display:block;width:700px;height:400px'>link</a><div style='width:50%;height:10px'></div>", None).unwrap();
    actor.input(Input::Resize(470, 900, 1.0), &|_| {}).unwrap();
    let events = Mutex::new(Vec::new());
    let emit = |e| events.lock().unwrap().push(e);
    actor.refresh_layout(&emit).unwrap();
    let zoom = 470.0_f64 / 700.0;
    assert!((f64::from(actor.zoom) - zoom).abs() < 0.002, "{}", actor.zoom);
    let expected = (1410.0 * zoom) as u32;
    assert!(actor.document_height.abs_diff(expected) <= 2, "{} vs {expected}", actor.document_height);
    assert!(events.lock().unwrap().iter().any(|e| matches!(e, BrowserEvent::Layout { width: 470, zoom, .. } if *zoom < 1.0)));
    assert_eq!(actor.cdp.eval("document.documentElement.scrollWidth<=document.documentElement.clientWidth".into()).unwrap(), true);
    assert_eq!(actor.anchor(460.0, 1100.0 * zoom).unwrap().as_deref(), Some("https://example.org/fit"));
    assert!(actor.layout_change().unwrap().is_none());
    actor.input(Input::Resize(800, 900, 1.0), &|_| {}).unwrap();
    actor.refresh_layout(&|_| {}).unwrap();
    assert_eq!(actor.zoom, 1.0);
    assert!(actor.document_height.abs_diff(1410) <= 1, "{}", actor.document_height);

    actor.load("<style>body{margin:0}</style><div style='width:474px;height:50px'></div><img style='max-width:100%' width=900 height=10>", None).unwrap();
    actor.input(Input::Resize(470, 900, 1.0), &|_| {}).unwrap();
    actor.refresh_layout(&|_| {}).unwrap();
    assert_eq!(actor.zoom, 1.0);
}

#[test]
#[ignore = "runs real sandboxed Chromium"]
fn chromium_stops_shrinking_at_the_minimum_and_tiles_columns() {
    let mut actor = Actor::start(Arc::new(AtomicBool::new(false)), false).unwrap();
    actor.load("<style>body{margin:0}</style><div style='display:flex;width:2000px;height:300px'><div style='width:1400px;background:#f00'></div><a href='https://example.org/far' style='display:block;width:600px;background:#00f'></a></div>", None).unwrap();
    actor.input(Input::Resize(470, 900, 1.0), &|_| {}).unwrap();
    let events = Mutex::new(Vec::new());
    let emit = |e| events.lock().unwrap().push(e);
    actor.refresh_layout(&emit).unwrap();
    assert_eq!(actor.zoom, MIN_ZOOM);
    assert!(actor.document_width.abs_diff(1300) <= 2, "{}", actor.document_width);
    assert!(actor.document_height.abs_diff(195) <= 2, "{}", actor.document_height);
    assert!(actor.layout_change().unwrap().is_none());
    assert!(events.lock().unwrap().iter().any(|e| matches!(e, BrowserEvent::Layout { width: 470, document_width, .. } if *document_width > 470)));

    actor.input(Input::VisibleRange(0, 195), &emit).unwrap();
    assert_eq!(actor.pending_tiles.iter().copied().collect::<Vec<_>>(), vec![TileKey { left: 0, top: 0 }]);
    actor.input(Input::VisibleColumns(900, 1300), &emit).unwrap();
    assert_eq!(
        actor.pending_tiles.iter().copied().collect::<Vec<_>>(),
        vec![TileKey { left: 0, top: 0 }, TileKey { left: 1024, top: 0 }]
    );
    let pixel = |left: u32, x: u32| {
        events.lock().unwrap().iter().rev().find_map(|e| match e {
            BrowserEvent::Tile { png, left: l, .. } if *l == left => {
                Some(image::load_from_memory(png).unwrap().into_rgb8().get_pixel(x, 50).0)
            }
            _ => None,
        }).unwrap()
    };
    while !actor.pending_tiles.is_empty() { actor.capture_next_tile(&emit).unwrap(); }
    assert!(events.lock().unwrap().iter().any(|e| matches!(e, BrowserEvent::Tile { left: 1024, width, .. } if width.abs_diff(276) <= 2)));
    assert_eq!(pixel(0, 100), [255, 0, 0]);
    assert_eq!(pixel(0, 1000), [0, 0, 255]);
    assert_eq!(pixel(1024, 100), [0, 0, 255]);

    actor.input(Input::Mouse("mousePressed".into(), 1200., 50., "left".into(), 1, 1), &emit).unwrap();
    actor.input(Input::Mouse("mouseReleased".into(), 1200., 50., "left".into(), 0, 1), &emit).unwrap();
    assert!(events.lock().unwrap().iter().any(|e| matches!(e, BrowserEvent::Link(url) if url == "https://example.org/far")));
    let (x, _) = actor.interaction_point(1200., 50.).unwrap();
    let scroll_x = actor.cdp.eval("scrollX".into()).unwrap().as_f64().unwrap();
    assert!(scroll_x > 0. && (0. ..470.).contains(&x) && (x + scroll_x - 1200.).abs() < 1., "{x} {scroll_x}");
    actor.refresh_layout(&emit).unwrap();
    while !actor.pending_tiles.is_empty() { actor.capture_next_tile(&emit).unwrap(); }
    assert_eq!(pixel(0, 100), [255, 0, 0], "tiles are in document coordinates whatever Chromium's own scroll");
    assert_eq!(pixel(1024, 100), [0, 0, 255]);
}

#[test]
#[ignore = "runs real sandboxed Chromium"]
fn chromium_two_visible_columns_settle_within_the_tile_caches() {
    let mut actor = Actor::start(Arc::new(AtomicBool::new(false)), false).unwrap();
    actor.load("<style>body{margin:0}</style><div style='width:2000px;height:8000px;background:linear-gradient(#f00,#00f)'></div>", None).unwrap();
    actor.input(Input::Resize(470, 900, 1.0), &|_| {}).unwrap();
    actor.refresh_layout(&|_| {}).unwrap();
    assert!(actor.document_width > 1024);
    actor.input(Input::VisibleRange(1500 - 512, 2400 + 512), &|_| {}).unwrap();
    actor.input(Input::VisibleColumns(800, 1270), &|_| {}).unwrap();
    assert!(actor.pending_tiles.len() <= TILE_LIMIT);
    assert!(actor.pending_tiles.iter().any(|k| k.left == 1024));
    while !actor.pending_tiles.is_empty() { actor.capture_next_tile(&|_| {}).unwrap(); }
    actor.schedule_tiles();
    assert!(actor.pending_tiles.is_empty(), "every wanted tile stays cached, so nothing is captured again");
}

#[test]
fn visible_rows_outrank_overscan_when_two_columns_fill_the_budget() {
    let wanted = wanted_tiles((1488, 5012), (800, 1270), (2000, 8000), 1024);
    assert_eq!(wanted.len(), TILE_LIMIT);
    for top in (1536..4500).step_by(512) {
        for left in [0, 1024] {
            assert!(wanted.contains(&TileKey { left, top }), "visible tile {left},{top} missing from {wanted:?}");
        }
    }
    assert_eq!(wanted_tiles((4096, 4608), (0, 760), (760, 8000), 1024)[0], TileKey { left: 0, top: 4096 });
}

#[test]
#[ignore = "runs real sandboxed Chromium"]
fn chromium_drops_zoom_that_cannot_fit_and_resists_sender_markup() {
    let mut actor = Actor::start(Arc::new(AtomicBool::new(false)), false).unwrap();
    let mut fit = |html: &str| {
        actor.load(html, None).unwrap();
        actor.input(Input::Resize(500, 900, 1.0), &|_| {}).unwrap();
        actor.refresh_layout(&|_| {}).unwrap();
        (actor.zoom, actor.document_width, actor.cdp.eval("document.body.innerText.trim()".into()).unwrap())
    };
    let (zoom, width, _) = fit("<style>body{margin:0}</style><div style='width:100%;padding:0 30px'>x</div>");
    assert_eq!((zoom, width), (1.0, 560), "overflow that grows as zoom shrinks scrolls at full size");
    let (zoom, width, _) = fit("<style>body{margin:0}</style><table style='width:700px'><tr><td>t</td></tr></table><div style='width:100%;padding:0 30px'>x</div>");
    assert!(zoom < 1.0 && zoom > MIN_ZOOM, "{zoom}");
    assert!(width > 508, "what zoom leaves above the minimum scrolls rather than being cut: {width}");
    let (zoom, _, text) = fit("<style>body{margin:0}</style><div id='overlookFitStyle'>keep</div><table style='width:700px'><tr><td>t</td></tr></table>");
    assert!(zoom < 1.0, "{zoom}");
    assert_eq!(text, "keep\nt");
    let (zoom, width, _) = fit("<html style='zoom:1!important'><body style='margin:0'><table style='width:700px'><tr><td>t</td></tr></table></body></html>");
    assert_eq!((zoom, width), (1.0, 700), "a zoom the email overrode is not reported, and the page scrolls");
}

#[test]
#[ignore = "runs real sandboxed Chromium"]
fn chromium_document_tiles_and_interaction() {
    let mut actor = Actor::start(Arc::new(AtomicBool::new(false)), false).unwrap();
    actor.load("<style>body{margin:0}html{scroll-behavior:smooth}</style><div style='height:1024px;background:red'>Unicode café 日本語 🦀</div><a style='display:block;height:1024px;background:blue' href='https://example.org/deep'>Deep link</a><div style='height:4000px;background:green'></div>", None).unwrap();
    actor.input(Input::Resize(760, 100, 2.0), &|_| {}).unwrap();
    let events = Mutex::new(Vec::new());
    let emit = |e| events.lock().unwrap().push(e);
    actor.refresh_layout(&emit).unwrap();
    assert_eq!(actor.height, 900);
    assert!(actor.document_height >= 6048);
    assert!(events.lock().unwrap().iter().any(|e| matches!(e, BrowserEvent::Layout { width: 760, height, .. } if *height >= 6048)));
    assert_eq!(actor.cdp.eval("getComputedStyle(document.documentElement).scrollbarWidth".into()).unwrap(), "none");
    let revision = actor.revision;
    while !actor.pending_tiles.is_empty() { actor.capture_next_tile(&emit).unwrap(); }
    let first = events.lock().unwrap().iter().find_map(|e| match e {
        BrowserEvent::Tile { png, top: 0, width, height, .. } => {
            assert_eq!((*width, *height), (760, 512));
            let pixels = image::load_from_memory(png).unwrap().into_rgb8();
            assert_eq!((pixels.width(), pixels.height()), (1520, 1024));
            Some(pixels.get_pixel(1000, 500).0)
        }, _ => None
    }).unwrap();
    assert_eq!(first, [255, 0, 0]);
    actor.input(Input::VisibleRange(1024, 1536), &emit).unwrap();
    while !actor.pending_tiles.is_empty() { actor.capture_next_tile(&emit).unwrap(); }
    let second = events.lock().unwrap().iter().find_map(|e| match e {
        BrowserEvent::Tile { png, top: 1024, .. } => Some(image::load_from_memory(png).unwrap().into_rgb8().get_pixel(1000, 500).0),
        _ => None
    }).unwrap();
    assert_eq!(second, [0, 0, 255]);
    assert_eq!(actor.cdp.eval("scrollY".into()).unwrap(), 0);
    let count = events.lock().unwrap().len();
    actor.input(Input::VisibleRange(1024, 1536), &emit).unwrap();
    actor.capture_next_tile(&emit).unwrap();
    assert_eq!(events.lock().unwrap().len(), count);
    actor.input(Input::ForgetTile(TileKey { left: 0, top: 1024 }, revision.wrapping_sub(1)), &emit).unwrap();
    assert!(actor.pending_tiles.is_empty());
    actor.input(Input::ForgetTile(TileKey { left: 0, top: 1024 }, revision), &emit).unwrap();
    assert!(actor.pending_tiles.contains(&TileKey { left: 0, top: 1024 }), "Frontend eviction must make the engine tile eligible again");
    while !actor.pending_tiles.is_empty() { actor.capture_next_tile(&emit).unwrap(); }
    assert!(events.lock().unwrap().len() > count);
    actor.input(Input::VisibleRange(4096, 4608), &emit).unwrap();
    assert_eq!(actor.pending_tiles.front(), Some(&TileKey { left: 0, top: 4096 }));
    actor.capture_next_tile(&emit).unwrap();
    assert_eq!(actor.cdp.eval("scrollY".into()).unwrap(), 0);
    actor.cdp.eval("document.body.tabIndex=-1;document.body.focus({preventScroll:true});window.scrollTo({top:0,behavior:'instant'})".into()).unwrap();
    actor.input(Input::Key("keyDown".into(), "Tab".into(), "Tab".into(), 0, None), &emit).unwrap();
    actor.input(Input::Key("keyUp".into(), "Tab".into(), "Tab".into(), 0, None), &emit).unwrap();
    assert_eq!(actor.cdp.eval("document.activeElement.getAttribute('data-overlook-link')".into()).unwrap(), "https://example.org/deep");
    assert!(events.lock().unwrap().iter().any(|e| matches!(e, BrowserEvent::Reveal {top:1024, bottom:2048})), "Keyboard focus must reveal document coordinates through the native scroller");
    for kind in ["mousePressed", "mouseReleased"] {
        actor.input(Input::Mouse(kind.into(), 20., 1100., "left".into(), if kind == "mousePressed" {1} else {0}, 1), &emit).unwrap();
    }
    assert_eq!(events.lock().unwrap().iter().filter(|e| matches!(e, BrowserEvent::Link(url) if url == "https://example.org/deep")).count(), 1);
    actor.select_all().unwrap();
    actor.selection(&emit).unwrap();
    assert!(events.lock().unwrap().iter().any(|e| matches!(e, BrowserEvent::Selection(s) if s.contains("café 日本語 🦀"))));
    actor.input(Input::Resize(640, 10, 2.0), &emit).unwrap();
    actor.refresh_layout(&emit).unwrap();
    assert!(actor.revision > revision);
    actor.cdp.eval("document.body.lastElementChild.style.height='5000px'".into()).unwrap();
    actor.refresh_layout(&emit).unwrap();
    assert!(actor.document_height >= 7048);
    assert!(actor.tiles.is_empty());
    actor.input(Input::VisibleRange(0, 100_000), &emit).unwrap();
    while !actor.pending_tiles.is_empty() { actor.capture_next_tile(&emit).unwrap(); }
    assert!(actor.tiles.len() <= 12);
    actor.load("<style>body{margin:0}</style><div style='height:100px'></div>", None).unwrap();
    assert_eq!(actor.measure_height().unwrap(), 100);
}

#[test]
#[ignore = "runs real sandboxed Chromium"]
fn chromium_email_paper_defaults_preserve_authored_colors() {
    let appearance = crate::theme::Palette::light().email_body_appearance(overlook_core::MessageBody::LightPaper);
    let fonts = overlook_core::FontPrefs::default();
    let mut actor = Actor::start(Arc::new(AtomicBool::new(false)), false).unwrap();
    for (source, paper, ink) in [
        ("<p>Synthetic unstyled message</p>", [255, 255, 255], "rgb(32, 36, 43)"),
        ("<style>body{background:#203040;color:#fafafa}</style><p>Authored stylesheet</p>", [32, 48, 64], "rgb(250, 250, 250)"),
        ("<body style='background:#203040;color:#fafafa'><p>Authored inline style</p></body>", [32, 48, 64], "rgb(250, 250, 250)"),
        ("<body bgcolor='#203040' text='#fafafa'><p>Authored legacy attributes</p></body>", [32, 48, 64], "rgb(250, 250, 250)"),
    ] {
        let document = appearance.prepare_document(source, &fonts);
        actor.load(&document.html, appearance.dark_paper()).unwrap();
        let (png, _, _) = actor.frame().unwrap();
        let pixels = image::load_from_memory(&png).unwrap().into_rgb8();
        assert_eq!(pixels.get_pixel(400, 50).0, paper, "{source}");
        assert_eq!(actor.cdp.eval("getComputedStyle(document.body).color".into()).unwrap(), ink, "{source}");
    }
}

#[test]
#[ignore = "runs real sandboxed Chromium"]
fn chromium_email_paper_matches_the_theme_across_message_sections() {
    let fonts = overlook_core::FontPrefs::default();
    let mut actor = Actor::start(Arc::new(AtomicBool::new(false)), false).unwrap();
    let mut other_dark = crate::theme::Palette::dark();
    other_dark.surface = gpui_kit::rgb(0x292238).into();
    for palette in [crate::theme::Palette::light(), crate::theme::Palette::dark(), other_dark] {
        for body in [overlook_core::MessageBody::LightPaper, overlook_core::MessageBody::MatchTheme, overlook_core::MessageBody::LightPaper] {
            let appearance = palette.email_body_appearance(body);
            let document = appearance.prepare_document(
                r##"
                <style>
                    #card { background: #fafafa !important; color: black; height: 100px; width: 600px; }
                    @media(prefers-color-scheme: dark) {
                        #card { border-top: 1px solid white; }
                        #footer { background: #121212; color: white; }
                    }
                    @media(max-width: 650px) { #card { background: #284563 !important; } }
                </style>
                <div id="card">Fictional message</div>
                <table cellpadding="0" cellspacing="0" width="600"><tr>
                    <td bgcolor="#ffffff" height="80">Fictional signature</td>
                    <td bgcolor="#e86714" width="150">Brand accent</td>
                </tr></table>
                <div id="footer" style="height:80px">Fictional disclaimer</div>
                "##,
                &fonts,
            );
            actor.load(&document.html, appearance.dark_paper()).unwrap();
            actor.refresh_layout(&|_| {}).unwrap();
            let (png, _, _) = actor.frame().unwrap();
            let pixels = image::load_from_memory(&png).unwrap().into_rgb8();
            let paper = appearance.paper.to_be_bytes();
            let paper = [paper[1], paper[2], paper[3]];
            assert_eq!(pixels.get_pixel(700, 50).0, paper);
            assert_eq!(pixels.get_pixel(400, 220).0, paper);
            if appearance.dark {
                assert_eq!(pixels.get_pixel(400, 50).0, paper);
                assert_eq!(pixels.get_pixel(400, 140).0, paper);
                assert_ne!(pixels.get_pixel(570, 140).0, paper, "keep the signature accent distinct");
                assert!((1..28).any(|y| (0..160).any(|x| {
                    pixels.get_pixel(x, y).0.iter().all(|&channel| channel > 192)
                })), "the authored black text should be readable on the dark card");
                actor.input(Input::Resize(640, 900, 1.0), &|_| {}).unwrap();
                actor.refresh_layout(&|_| {}).unwrap();
                assert_eq!(actor.cdp.eval("getComputedStyle(document.querySelector('#card')).backgroundColor".into()).unwrap(), "rgb(40, 69, 99)");
                actor.input(Input::Resize(800, 900, 1.0), &|_| {}).unwrap();
                actor.refresh_layout(&|_| {}).unwrap();
                let (png, _, _) = actor.frame().unwrap();
                assert_eq!(image::load_from_memory(&png).unwrap().into_rgb8().get_pixel(400, 50).0, paper);
            } else {
                assert_eq!(pixels.get_pixel(400, 50).0, [250, 250, 250]);
                assert_eq!(pixels.get_pixel(400, 140).0, [255, 255, 255]);
            }
            assert_eq!(actor.cdp.eval("getComputedStyle(document.querySelector('#card')).borderTopWidth".into()).unwrap(), if appearance.dark { "1px" } else { "0px" });
        }
    }
}

#[test]
#[ignore = "runs real sandboxed Chromium"]
fn chromium_dark_paper_keeps_notification_text_and_links_readable() {
    let fonts = overlook_core::FontPrefs::default();
    let mut actor = Actor::start(Arc::new(AtomicBool::new(false)), false).unwrap();
    let appearance = crate::theme::Palette::dark().email_body_appearance(overlook_core::MessageBody::MatchTheme);
    let document = appearance.prepare_document(
        r#"<p>Merged <a id="pr" href="https://example.test/pull/1">#189</a> into main.</p>
        <p style="font-size:small;color:#666">&mdash;<br><span id="muted">Reply to this email directly,</span> <a id="view" href="https://example.test/view">view it on the site</a>.</p>"#,
        &fonts,
    );
    actor.load(&document.html, appearance.dark_paper()).unwrap();
    actor.refresh_layout(&|_| {}).unwrap();
    let (png, _, _) = actor.frame().unwrap();
    let pixels = image::load_from_memory(&png).unwrap().into_rgb8();
    let paper = appearance.paper.to_be_bytes();
    assert_eq!(pixels.get_pixel(700, 5).0, [paper[1], paper[2], paper[3]]);
    for id in ["pr", "muted", "view"] {
        let rect: Vec<u32> = serde_json::from_value(
            actor.cdp.eval(format!("(r => [r.left, r.top, r.right, r.bottom].map(Math.round))(document.getElementById('{id}').getBoundingClientRect())")).unwrap(),
        )
        .unwrap();
        let brightest = (rect[1]..rect[3])
            .flat_map(|y| (rect[0]..rect[2]).map(move |x| (x, y)))
            .map(|(x, y)| pixels.get_pixel(x, y).0.iter().map(|&c| u32::from(c)).sum::<u32>() / 3)
            .max()
            .unwrap();
        assert!(brightest > 150, "#{id} is too dim on dark paper: {brightest}, rect {rect:?}");
        assert!(
            (rect[1]..rect[3]).all(|y| (rect[0]..rect[2]).all(|x| pixels.get_pixel(x, y).0.iter().any(|&c| c < 200))),
            "#{id} should not sit on a white block, rect {rect:?}"
        );
    }
}

#[test]
#[ignore = "runs real sandboxed Chromium"]
fn chromium_email_paper_keeps_sender_hover_and_disclosure_colors() {
    let appearance = crate::theme::Palette::dark().email_body_appearance(overlook_core::MessageBody::MatchTheme);
    let document = appearance.prepare_document(
        r##"
            <style>
                .button, summary { background: white; width: 160px; height: 40px; }
                @media (prefers-color-scheme: dark) {
                    .button:hover { background: #e86714 !important; }
                }
                details[open] summary { background: #284563 !important; }
            </style>
            <a class="button" style="display:block" href="https://example.org/">Synthetic link</a>
            <details><summary>Earlier message</summary><p>Synthetic history</p></details>
        "##,
        &overlook_core::FontPrefs::default(),
    );
    let mut actor = Actor::start(Arc::new(AtomicBool::new(false)), false).unwrap();
    actor.load(&document.html, appearance.dark_paper()).unwrap();
    actor.refresh_layout(&|_| {}).unwrap();
    let color = |actor: &mut Actor, selector: &str| {
        actor.cdp.eval(format!("getComputedStyle(document.querySelector({selector:?})).backgroundColor")).unwrap()
    };
    let paper = color(&mut actor, "body");
    assert_eq!(color(&mut actor, ".button"), paper);
    assert_eq!(color(&mut actor, "summary"), paper);

    for (x, y, expected) in [(15., 10., "rgb(232, 103, 20)".into()), (-1., -1., paper.clone())] {
        let moved = Input::Mouse("mouseMoved".into(), x, y, "none".into(), 0, 0);
        assert!(actor.input(moved, &|_| {}).unwrap(), "hover changes require repainting");
        actor.refresh_layout(&|_| {}).unwrap();
        assert_eq!(color(&mut actor, ".button"), expected);
    }

    for (kind, buttons) in [("mousePressed", 1), ("mouseReleased", 0)] {
        let click = Input::Mouse(kind.into(), 15., 50., "left".into(), buttons, 1);
        assert!(actor.input(click, &|_| {}).unwrap());
    }
    actor.refresh_layout(&|_| {}).unwrap();
    assert_eq!(color(&mut actor, "summary"), "rgb(40, 69, 99)");

    let enter = Input::Key("keyDown".into(), "Enter".into(), "Enter".into(), 0, None);
    assert!(actor.input(enter, &|_| {}).unwrap());
    actor.refresh_layout(&|_| {}).unwrap();
    assert_eq!(color(&mut actor, "summary"), paper);
}

#[test]
#[ignore = "runs real sandboxed Chromium"]
fn chromium_email_paper_skips_hover_repaints_without_sender_hover_styles() {
    let appearance = crate::theme::Palette::dark().email_body_appearance(overlook_core::MessageBody::MatchTheme);
    let document = appearance.prepare_document(
        "<style>td { width: 80px; height: 40px; background: white; }</style><table><tr><td>One</td><td>Two</td></tr></table>",
        &overlook_core::FontPrefs::default(),
    );
    let mut actor = Actor::start(Arc::new(AtomicBool::new(false)), false).unwrap();
    actor.load(&document.html, appearance.dark_paper()).unwrap();
    actor.refresh_layout(&|_| {}).unwrap();
    for (x, y) in [(15., 10.), (100., 10.), (-1., -1.)] {
        let moved = Input::Mouse("mouseMoved".into(), x, y, "none".into(), 0, 0);
        assert!(!actor.input(moved, &|_| {}).unwrap(), "ordinary pointer movement keeps the existing tiles");
    }
}

#[test]
#[ignore = "runs real sandboxed Chromium"]
fn chromium_nested_scroll_edges() {
    let mut actor = Actor::start(Arc::new(AtomicBool::new(false)), false).unwrap();
    let doc = overlook_core::browser::prepare_document("<div style='height:60px;overflow:auto'><div style='height:200px'>Synthetic nested panel</div></div>");
    actor.load(&doc.html, None).unwrap();
    actor.input(Input::Resize(320, 300, 1.0), &|_| {}).unwrap();
    actor.frame().unwrap();
    let events = Mutex::new(Vec::new());
    actor
        .update_pointer_state(10., 10., &|e| events.lock().unwrap().push(e))
        .unwrap();
    assert!(matches!(
        events.lock().unwrap().last(),
        Some(BrowserEvent::Scrollability {
            up: false,
            down: true,
            ..
        })
    ));
    actor.cdp.eval("document.querySelector('body div').scrollTop=1000".into()).unwrap();
    thread::sleep(Duration::from_millis(150));
    actor
        .update_pointer_state(10., 10., &|e| events.lock().unwrap().push(e))
        .unwrap();
    assert!(matches!(
        events.lock().unwrap().last(),
        Some(BrowserEvent::Scrollability {
            up: true,
            down: false,
            ..
        })
    ));
}

#[test]
#[ignore = "runs real sandboxed Chromium"]
fn chromium_authored_card_layout_and_hidpi() {
    let source =
        include_str!("../../overlook-core/tests/fixtures/formatting/browser-card.html");
    let document = overlook_core::browser::prepare_document(source);
    let mut actor = Actor::start(Arc::new(AtomicBool::new(false)), false).unwrap();
    actor.load(&document.html, None).unwrap();
    actor.input(Input::Resize(760, 600, 1.25), &|_| {}).unwrap();
    let styles = actor.cdp.eval(r#"JSON.stringify((()=>{
        const card=document.querySelector('.card'), button=document.querySelector('.button'), panel=document.querySelector('.panel'), title=document.querySelector('h1');
        return {width:card.getBoundingClientRect().width, radius:getComputedStyle(card).borderRadius, padding:getComputedStyle(card).padding,
            buttonRadius:getComputedStyle(button).borderRadius, buttonColor:getComputedStyle(button).backgroundColor,
            panelColor:getComputedStyle(panel).backgroundColor, titleSize:getComputedStyle(title).fontSize,
            titleWeight:getComputedStyle(title).fontWeight, bodyClass:document.body.className};
    })())"#.into()).unwrap();
    let styles: Value = serde_json::from_str(styles.as_str().unwrap()).unwrap();
    assert_eq!(styles["width"], 640);
    assert_eq!(styles["radius"], "24px");
    assert_eq!(styles["padding"], "32px");
    assert_eq!(styles["buttonRadius"], "999px");
    assert_eq!(styles["buttonColor"], "rgb(11, 87, 208)");
    assert_eq!(styles["panelColor"], "rgb(241, 243, 244)");
    assert_eq!(styles["titleSize"], "28px"); // 1.4rem uses actual 20px HTML root
    assert_eq!(styles["titleWeight"], "700");
    assert_eq!(styles["bodyClass"], "message");
    let (png, width, height) = actor.frame().unwrap();
    assert_eq!(width, 760); // CSS pixels, never the 950 physical PNG pixels
    assert_eq!(height, 900);
    assert_eq!(u32::from_be_bytes(png[16..20].try_into().unwrap()), 950);
    let pixels = image::load_from_memory(&png).unwrap().into_rgb8();
    let rects = actor.cdp.eval("['.card','.button','.panel'].map(s=>{const r=document.querySelector(s).getBoundingClientRect();return [r.x,r.y,r.width,r.height]})".into()).unwrap();
    let sample = |index: usize, dx: f64, dy: f64| {
        let x = (rects[index][0].as_f64().unwrap() + dx) * 1.25;
        let y = (rects[index][1].as_f64().unwrap() + dy) * 1.25;
        pixels.get_pixel(x.floor() as u32, y.floor() as u32).0
    };
    assert_eq!(sample(0, 2., 2.), [255, 255, 255]); // outside rounded card corner
    assert_eq!(
        sample(1, 12., rects[1][3].as_f64().unwrap() / 2.),
        [11, 87, 208]
    );
    assert_eq!(sample(2, 8., 40.), [241, 243, 244]); // actual painted gray panel
    assert_eq!(sample(2, 2., 2.), [255, 255, 255]); // rounded panel corner
                                                    // This opt-in output is ONLY the committed fictional fixture above.
    if let Some(path) = std::env::var_os("OVERLOOK_SYNTHETIC_CAPTURE") {
        fs::write(path, &png).unwrap();
    }
    actor.input(Input::Resize(360, 600, 1.0), &|_| {}).unwrap();
    assert_eq!(
        actor
            .cdp
            .eval("getComputedStyle(document.querySelector('.card')).padding".into())
            .unwrap(),
        "16px"
    );
    assert_eq!(
        actor
            .cdp
            .eval("document.querySelector('.card').getBoundingClientRect().width".into())
            .unwrap(),
        360
    );
}

#[test]
#[ignore = "runs real sandboxed Chromium with synthetic thread history"]
fn chromium_thread_history_expands_and_collapses_with_pointer_and_keyboard() {
    use overlook_core::thread_history::{HistoryBody, HistoryMessage};
    let old = "<p>The synthetic project update is ready for the team to review.</p><div style='height:2400px'>Earlier discussion</div>";
    let source = format!("<p>Thanks, we will review the update.</p><div id=divRplyFwdMsg>From: Test sender<br>Sent: Monday</div>{old}");
    let messages = [
        HistoryMessage { id: "old".into(), subject: "Test".into(), body: HistoryBody::Html(old.into()) },
        HistoryMessage { id: "reply".into(), subject: "Re: Test".into(), body: HistoryBody::Html(source) },
    ];
    let folded = overlook_core::thread_history::prepare(&messages, || true).remove(&overlook_core::MessageId::from("reply")).unwrap();
    let document = overlook_core::browser::prepare_document(&folded);
    let mut actor = Actor::start(Arc::new(AtomicBool::new(false)), false).unwrap();
    actor.load(&document.html, None).unwrap();
    actor.refresh_layout(&|_| {}).unwrap();
    let closed = actor.document_height;
    assert!(closed < 300);
    let point = actor.cdp.eval("(()=>{const r=document.querySelector('summary').getBoundingClientRect();return [r.x+10,r.y+10]})()".into()).unwrap();
    let (x,y) = (point[0].as_f64().unwrap(),point[1].as_f64().unwrap());
    for (kind,buttons) in [("mousePressed",1),("mouseReleased",0)] {
        actor.input(Input::Mouse(kind.into(), x, y, "left".into(), buttons, 1), &|_| {}).unwrap();
    }
    actor.refresh_layout(&|_| {}).unwrap();
    assert!(actor.document_height > closed + 2000);
    assert_eq!(actor.cdp.eval("document.querySelector('details').open".into()).unwrap(), true);
    // The summary remains keyboard-operable with sender scripts disabled.
    assert_eq!(actor.cdp.eval("document.activeElement.localName".into()).unwrap(), "summary");
    actor.input(Input::Key("keyDown".into(), "Enter".into(), "Enter".into(), 0, None), &|_| {}).unwrap();
    actor.input(Input::Key("keyUp".into(), "Enter".into(), "Enter".into(), 0, None), &|_| {}).unwrap();
    actor.refresh_layout(&|_| {}).unwrap();
    assert_eq!(actor.cdp.eval("document.querySelector('details').open".into()).unwrap(), false);
    assert_eq!(actor.document_height, closed);
}

#[test]
#[ignore = "runs real sandboxed /usr/bin/chromium"]
fn chromium_handle_last_clone_lifetime() {
    let handle = BrowserHandle::new("<p>Synthetic API selection</p>".into(), false, None);
    let clone = handle.clone();
    let stop = handle.0.stop.clone();
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let events = handle.drain_events();
        assert!(
            !events.iter().any(|e| matches!(e, BrowserEvent::Error(_))),
            "{events:?}"
        );
        if events
            .iter()
            .any(|e| matches!(e, BrowserEvent::Tile { .. }))
        {
            break;
        }
        assert!(Instant::now() < deadline, "no browser tile");
        thread::sleep(Duration::from_millis(10));
    }
    drop(handle);
    assert!(!stop.load(Ordering::Acquire));
    clone.select_all();
    clone.copy_selection();
    loop {
        if clone.drain_events().iter().any(|e| matches!(e, BrowserEvent::Selection(s) if s.contains("Synthetic API selection"))) { break; }
        assert!(Instant::now() < deadline, "no browser selection");
        thread::sleep(Duration::from_millis(10));
    }
    drop(clone);
    while WORKERS.load(Ordering::Acquire) != 0 {
        assert!(Instant::now() < deadline, "last clone did not reap worker");
        thread::sleep(Duration::from_millis(10));
    }
    assert!(stop.load(Ordering::Acquire));
}
