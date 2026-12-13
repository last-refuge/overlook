use super::{allowed_url, browser_handles_key, browser_key, document_hash, local_position, MessageRenderer};
use crate::browser_engine::{TileKey, TILE_LIMIT};
use gpui_kit::{point, px, size, Bounds, Keystroke};

fn tiny_frame() -> std::sync::Arc<gpui_kit::RenderImage> {
    let mut png = Vec::new();
    image::RgbaImage::new(1, 1).write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
    super::decode_frame(&png).unwrap()
}

#[test]
fn finished_renders_are_found_by_document_and_size_and_bounded() {
    let size = (760, 1.25);
    assert!(!super::is_rendered("<p>a</p>", false, None, size));
    let key = super::render_key(document_hash("<p>a</p>", false, None), size);
    super::remember_render(super::FinishedRender { key, height: 640, zoom: 1.0, document_width: 760, tiles: vec![super::FinishedTile {
            left: 0,
            top: 0,
            width: 760,
            height: 512,
            image: tiny_frame(),
        }],
    });
    assert!(super::is_rendered("<p>a</p>", false, None, size));
    // Another width, theme or consent is another render.
    assert!(!super::is_rendered("<p>a</p>", false, None, (900, 1.25)));
    assert!(!super::is_rendered("<p>a</p>", false, Some(0x17242C), size));
    assert!(!super::is_rendered("<p>a</p>", true, None, size));
    let dark_key = super::render_key(document_hash("<p>a</p>", false, Some(0x17242C)), size);
    assert_ne!(dark_key, super::render_key(document_hash("<p>a</p>", false, Some(0x292238)), size));
    assert_eq!(super::finished_render(key).map(|r| r.height), Some(640));
    for i in 0..super::FINISHED_LIMIT {
        let doc = format!("<p>{i}</p>");
        let key = super::render_key(document_hash(&doc, false, None), size);
        super::remember_render(super::FinishedRender { key, height: 1, zoom: 1.0, document_width: 760, tiles: Vec::new() });
    }
    assert!(!super::is_rendered("<p>a</p>", false, None, size), "oldest render is evicted");
}

fn tile(top: u32, revision: u64, value: u8) -> super::EncodedTile {
    super::EncodedTile {
        bytes: vec![value],
        view_width: 400,
        left: 0,
        width: 400,
        height: 512,
        top,
        revision,
    }
}

// Exercise the real worker and frontend ownership without a GUI or BGRA decode.
fn chromium_cache_fixture() -> crate::browser_engine::BrowserHandle {
    let sections = (0..32)
        .map(|i| format!("<section style='height:512px;background:rgb({},{},{})'></section>",
            i * 7, i * 3, i * 5))
        .collect::<String>();
    let handle = crate::browser_engine::BrowserHandle::new(
        format!("<html><head><style>html,body{{margin:0;padding:0}}</style></head><body>{sections}</body></html>"),
        false,
        None,
    );
    handle.resize(400, 900, 1.0);
    // The worker adds one overscan tile: exactly twelve offsets, 0..=5632.
    handle.visible_range(0, 11 * 512);
    handle
}

fn drain_frontend_tiles(
    handle: &crate::browser_engine::BrowserHandle,
    tiles: &mut super::Tiles<Vec<u8>>,
) -> (usize, Vec<(TileKey, u64)>) {
    let mut count = 0;
    let mut evicted = Vec::new();
    for event in handle.drain_events() {
        match event {
            super::BrowserEvent::Error(error) => panic!("Chromium: {}", super::classify_error(&error, tiles.cached.is_empty())),
            super::BrowserEvent::TileInvalidate { revision } => {
                tiles.revision(revision);
            }
            super::BrowserEvent::Tile { png, view_width, left, width, height, top, revision } => {
                count += 1;
                assert!(!png.is_empty());
                if let Some(key) = tiles.offer(super::EncodedTile {
                    bytes: png, view_width, left, width, height, top, revision,
                }) {
                    evicted.push((key, revision));
                }
                while let Some((generation, tile)) = tiles.start() {
                    assert!(tiles.finish(generation, tile.key(), tile.revision));
                    if let Some(key) = tiles.insert(tile.key(), tile.width, tile.height, tile.bytes) {
                        evicted.push((key, tile.revision));
                    }
                }
            }
            _ => {}
        }
    }
    (count, evicted)
}

fn populate_chromium_frontend(
    handle: &crate::browser_engine::BrowserHandle,
    tiles: &mut super::Tiles<Vec<u8>>,
) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while tiles.cached.len() < TILE_LIMIT {
        let (_, evicted) = drain_frontend_tiles(handle, tiles);
        for (key, revision) in evicted {
            handle.forget_tile(key, revision);
        }
        assert!(std::time::Instant::now() < deadline, "initial twelve tiles timed out");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let settled = std::time::Instant::now() + std::time::Duration::from_millis(1500);
    while std::time::Instant::now() < settled || !tiles.pending.is_empty() {
        let (_, evicted) = drain_frontend_tiles(handle, tiles);
        for (key, revision) in evicted {
            handle.forget_tile(key, revision);
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let mut offsets = tiles.cached.iter().map(|tile| tile.top).collect::<Vec<_>>();
    offsets.sort_unstable();
    assert_eq!(offsets, (0..12).map(|i| i * 512).collect::<Vec<_>>());
}

#[test]
#[ignore = "runs real sandboxed Chromium; no GUI or private data"]
fn browser_body_frontend_eviction_ack_restores_backend_cached_tile() {
    let handle = chromium_cache_fixture();
    let mut tiles = super::Tiles::<Vec<u8>>::new();
    populate_chromium_frontend(&handle, &mut tiles);
    let original_tiles = tiles.cached.iter()
        .map(|tile| (tile.top, tile.image.clone()))
        .collect::<std::collections::HashMap<_, _>>();
    // Pin the oldest backend offset in the frontend, making their LRU victims differ.
    tiles.visible((0, 1));
    handle.visible_range(11 * 512, 12 * 512);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let (victim, revision) = loop {
        let (_, evicted) = drain_frontend_tiles(&handle, &mut tiles);
        if !evicted.is_empty() {
            assert_eq!(evicted.len(), 1);
            let (key, revision) = evicted[0];
            break (key.top, revision);
        }
        assert!(std::time::Instant::now() < deadline, "thirteenth tile timed out");
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    assert_ne!(victim, 0, "frontend must not choose the backend's oldest offset");
    assert!(tiles.cached.iter().any(|tile| tile.top == 0));
    assert!(!tiles.cached.iter().any(|tile| tile.top == victim));
    tiles.visible((victim, victim + 1));
    handle.visible_range(victim, victim + 1);
    // Deliberately defer the eviction acknowledgement: backend still owns this offset.
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(300);
    while std::time::Instant::now() < deadline {
        let (count, evicted) = drain_frontend_tiles(&handle, &mut tiles);
        assert_eq!(count, 0, "backend should still consider the frontend victim cached");
        assert!(evicted.is_empty());
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    handle.forget_tile(TileKey { left: 0, top: victim }, revision);
    // The range is unchanged: ForgetTile itself must reschedule the missing demand.
    handle.visible_range(victim, victim + 1);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let mut captures = 0;
    while !tiles.cached.iter().any(|tile| tile.top == victim) {
        let (count, evicted) = drain_frontend_tiles(&handle, &mut tiles);
        captures += count;
        for (key, revision) in evicted {
            handle.forget_tile(key, revision);
        }
        assert!(std::time::Instant::now() < deadline, "acknowledged offset not redelivered within 2s");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(captures, 1);
    assert_eq!(tiles.revision, Some(revision));
    assert_eq!(
        &tiles.cached.iter().find(|tile| tile.top == victim).unwrap().image,
        &original_tiles[&victim],
        "redelivered tile must contain the original deterministic section",
    );
}

#[test]
#[ignore = "runs real sandboxed Chromium; no GUI or private data"]
fn browser_body_unchanged_visible_range_does_not_capture_populated_tiles() {
    let handle = chromium_cache_fixture();
    let mut tiles = super::Tiles::<Vec<u8>>::new();
    populate_chromium_frontend(&handle, &mut tiles);
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(600);
    let mut captures = 0;
    while std::time::Instant::now() < deadline {
        handle.visible_range(0, 11 * 512);
        let (count, evicted) = drain_frontend_tiles(&handle, &mut tiles);
        captures += count;
        assert!(evicted.is_empty());
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(captures, 0, "unchanged populated range must not emit new captures");
    assert_eq!(tiles.cached.len(), TILE_LIMIT);
}

#[test]
fn browser_body_failure_classification_is_private_and_exact() {
    for (raw, code) in [
        ("Chromium pipe closed", "pipeClosed"),
        ("Chromium command timed out", "timeout"),
        ("Trusted browser DOM operation failed", "DOMUpdate"),
        ("Chromium rejected Page.captureScreenshot", "captureFailed"),
        ("Chromium rejected Fetch.fulfillRequest", "resourceCompletion"),
        ("Browser tile size limit exceeded", "limit"),
        ("Invalid Chromium tile", "decodeFailed"),
    ] {
        assert_eq!(super::classify_error(raw, false), code);
        let private = format!("{raw} https://private.example/token?secret=mail");
        assert_eq!(super::classify_error(&private, true), "engineStopped");
    }
    let missing = "Chromium is not installed; configure OVERLOOK_BROWSER_BIN";
    assert_eq!(super::classify_error(missing, true), "missingBinary");
    assert_eq!(super::classify_error(missing, false), "engineStopped");
    assert!(super::failure_message("missingBinary", false).contains("Install Chromium"));
    for raw in ["Cannot start sandboxed Chromium", "Cannot start browser worker", "https://private.example/secret"] {
        let code = super::classify_error(raw, true);
        assert!(!super::failure_message(code, false).contains("Install"));
        assert!(!super::failure_message(code, false).contains("private"));
    }
}

#[test]
fn browser_body_failure_retains_tiles_height_and_rejects_active_decode() {
    let mut tiles = super::Tiles::new();
    tiles.offer(tile(0, 1, 0));
    let (generation, active) = tiles.start().unwrap();
    tiles.insert(TileKey { left: 0, top: 512 }, 400, 512, 42);
    let mut height = 4096;
    super::freeze_failure(&mut tiles, &mut height);
    assert_eq!(height, 4096);
    assert_eq!(tiles.cached.len(), 1);
    assert_eq!(tiles.cached[0].image, 42);
    assert!(!tiles.finish(generation, TileKey { left: 0, top: active.top }, active.revision));
    assert!(tiles.pending.is_empty());
    assert!(super::failure_message("decodeFailed", true).contains("Content is frozen"));
    let mut empty = super::Tiles::<u32>::new();
    super::freeze_failure(&mut empty, &mut height);
    assert_eq!(height, 160);
}

#[test]
fn browser_body_retry_resets_generation_and_preserves_prepared_consent() {
    for allow_remote in [false, true] {
        for dark_paper in [None, Some(0x17242C)] {
            let prepared = super::RetryDocument::new("<p>original</p>".into(), allow_remote, dark_paper);
            let html = prepared.html.clone();
            let mut tiles = super::Tiles::<u32>::new();
            tiles.offer(tile(0, 1, 0));
            let (generation, _) = tiles.start().unwrap();
            tiles.reset();
            tiles.offer(tile(0, 1, 1));
            assert!(!tiles.finish(generation, TileKey { left: 0, top: 0 }, 1));
            let (new_generation, active) = tiles.start().unwrap();
            assert!(tiles.finish(new_generation, TileKey { left: 0, top: active.top }, active.revision));
            assert!(std::sync::Arc::ptr_eq(&html, &prepared.html));
            assert_eq!(&*prepared.html, "<p>original</p>");
            assert_eq!(prepared.allow_remote, allow_remote);
            assert_eq!(prepared.dark_paper, dark_paper);
        }
    }
}

#[test]
fn pending_tiles_coalesce_by_offset_not_entire_frame() {
    let mut tiles = super::Tiles::<u32>::new();
    tiles.offer(tile(0, 1, 1));
    let (generation, active) = tiles.start().unwrap();
    tiles.offer(tile(512, 1, 2));
    tiles.offer(tile(1024, 1, 3));
    tiles.offer(tile(512, 1, 4));
    assert!(tiles.start().is_none());
    assert!(tiles.finish(generation, TileKey { left: 0, top: active.top }, active.revision));
    assert_eq!(tiles.pending.len(), 2);
    assert_eq!(
        tiles.pending.iter().find(|t| t.top == 512).unwrap().bytes,
        [4]
    );
    for top in 0..100 {
        tiles.offer(tile(top * 512, 1, 0));
    }
    assert_eq!(tiles.pending.len(), TILE_LIMIT);
}

#[test]
fn reflow_keeps_paint_until_new_revision_replaces_it() {
    let mut tiles = super::Tiles::<u32>::new();
    tiles.offer(tile(0, 1, 1));
    let (old_generation, _) = tiles.start().unwrap();
    tiles.insert(TileKey { left: 0, top: 0 }, 400, 512, 1);
    assert!(tiles.revision(2));
    assert_eq!(tiles.cached[0].image, 1, "Do not blank the visible body during layout updates");
    assert!(!tiles.finish(old_generation, TileKey { left: 0, top: 0 }, 1));
    tiles.offer(tile(0, 2, 2));
    let (generation, new_tile) = tiles.start().unwrap();
    assert!(tiles.finish(generation, TileKey { left: 0, top: new_tile.top }, new_tile.revision));
    tiles.insert(TileKey { left: 0, top: 0 }, 400, 512, 2);
    assert_eq!(tiles.cached.len(), 1);
    assert_eq!(tiles.cached[0].image, 2);
    tiles.offer(tile(0, 1, 3));
    assert!(tiles.pending.is_empty(), "A late old revision cannot overwrite new paint");
    tiles.reset();
    assert!(tiles.cached.is_empty(), "Explicit document/consent reset must discard previous pixels");
}

#[test]
fn invalidation_rejects_old_decode_without_parallel_work() {
    let mut tiles = super::Tiles::<u32>::new();
    tiles.offer(tile(0, 1, 1));
    let (old_generation, _) = tiles.start().unwrap();
    tiles.insert(TileKey { left: 0, top: 0 }, 400, 512, 1);
    tiles.invalidate(); // resize: wait for a newer backend revision
    tiles.awaiting_revision = true;
    tiles.offer(tile(512, 1, 2));
    assert!(tiles.pending.is_empty());
    assert!(tiles.cached.is_empty());
    assert!(!tiles.revision(1));
    assert!(tiles.revision(2));
    tiles.offer(tile(512, 2, 3));
    assert!(tiles.start().is_none());
    assert!(!tiles.finish(old_generation, TileKey { left: 0, top: 0 }, 1));
    let (generation, active) = tiles.start().unwrap();
    assert_ne!(generation, old_generation);
    assert!(tiles.finish(generation, TileKey { left: 0, top: active.top }, active.revision));
    tiles.offer(tile(0, 1, 0));
    assert!(tiles.pending.is_empty());
}

#[test]
fn replaced_active_offset_and_error_cannot_publish() {
    let mut tiles = super::Tiles::<u32>::new();
    tiles.offer(tile(0, 1, 1));
    let (generation, _) = tiles.start().unwrap();
    tiles.offer(tile(0, 1, 2));
    tiles.offer(tile(512, 1, 3));
    assert!(!tiles.finish(generation, TileKey { left: 0, top: 0 }, 1));
    let (generation, active) = tiles.start().unwrap();
    tiles.invalidate();
    assert!(!tiles.finish(generation, TileKey { left: 0, top: active.top }, active.revision));
    assert!(tiles.start().is_none());
}

#[test]
fn lru_is_bounded_and_visible_tiles_are_pinned() {
    let mut tiles = super::Tiles::new();
    tiles.visible((0, 1024));
    for top in 0..100 {
        tiles.insert(TileKey { left: 0, top: top * 512 }, 400, 512, top);
    }
    assert_eq!(tiles.cached.len(), TILE_LIMIT);
    assert!(tiles.cached.iter().any(|t| t.top == 0));
    assert!(tiles.cached.iter().any(|t| t.top == 512));
    assert!(!tiles.cached.iter().any(|t| t.top == 1024));
    tiles.visible((99 * 512, 100 * 512));
    tiles.insert(TileKey { left: 0, top: 100 * 512 }, 400, 512, 100);
    assert!(!tiles.cached.iter().any(|t| t.top == 0));
    assert!(tiles.cached.iter().any(|t| t.top == 99 * 512));
    tiles.revision(2);
    assert_eq!(tiles.cached.len(), TILE_LIMIT, "Reflow retains paint without allocating a second cache");
}

#[test]
fn tiles_in_hidden_columns_are_evicted_first() {
    let mut tiles = super::Tiles::new();
    tiles.visible((0, 1024));
    tiles.columns((1100, 1500));
    for top in 0..6 {
        tiles.insert(TileKey { left: 0, top: top * 512 }, 1024, 512, top);
        tiles.insert(TileKey { left: 1024, top: top * 512 }, 476, 512, 100 + top);
    }
    tiles.insert(TileKey { left: 0, top: 6 * 512 }, 1024, 512, 6);
    assert_eq!(tiles.cached.len(), TILE_LIMIT);
    assert!(tiles.cached.iter().any(|t| (t.left, t.top) == (1024, 0)));
    assert!(tiles.cached.iter().any(|t| (t.left, t.top) == (1024, 512)));
    assert!(!tiles.cached.iter().any(|t| (t.left, t.top) == (0, 0)), "a visible row in a hidden column goes first");
}

#[test]
fn visible_columns_follow_the_clipping_mask() {
    let surface = Bounds::new(point(px(-300.), px(0.)), size(px(1300.), px(200.)));
    let pane = Bounds::new(point(px(0.), px(0.)), size(px(470.), px(900.)));
    assert_eq!(super::visible_columns(surface, pane), (300, 770));
    let past = Bounds::new(point(px(-1000.), px(0.)), size(px(1300.), px(200.)));
    assert_eq!(super::visible_columns(past, pane), (1000, 1300));
}

#[test]
fn cached_overscan_is_refreshed_without_a_redecode() {
    let mut tiles = super::Tiles::new();
    for top in 0..TILE_LIMIT as u32 {
        tiles.insert(TileKey { left: 0, top: top * 512 }, 400, 512, top);
    }
    tiles.visible((512, 1024));
    tiles.insert(TileKey { left: 0, top: 12 * 512 }, 400, 512, 12);
    assert!(tiles.cached.iter().any(|t| t.top == 0));
    assert!(tiles.cached.iter().any(|t| t.top == 3 * 512));
    assert!(!tiles.cached.iter().any(|t| t.top == 4 * 512));
    assert_eq!(tiles.cached.len(), TILE_LIMIT);
    assert!(tiles.pending.is_empty());
}

#[test]
fn clipped_visibility_does_not_shrink_document_and_mouse_is_document_relative() {
    let bounds = Bounds::new(point(px(100.), px(-2048.)), size(px(400.), px(100_000.)));
    let mask = Bounds::new(point(px(100.), px(0.)), size(px(400.), px(160.)));
    assert_eq!(super::visible_range(bounds, mask, 100_000), (2048, 2208));
    assert_eq!(super::request_range((2048, 2208), 100_000), (1536, 2720));
    assert_eq!(
        local_position(point(px(125.), px(40.)), bounds),
        (25., 2088.)
    );
    assert_eq!(
        super::request_range((99_900, 100_000), 100_000),
        (99_388, 100_000)
    );
}
#[test]
fn coordinates_are_css_relative() {
    assert_eq!(
        local_position(
            point(px(125.0), px(240.0)),
            Bounds::new(point(px(100.0), px(200.0)), size(px(400.0), px(300.0)))
        ),
        (25.0, 40.0)
    );
}
#[test]
fn keys_and_unicode() {
    assert_eq!(
        browser_key("left"),
        ("ArrowLeft".into(), "ArrowLeft".into())
    );
    assert_eq!(browser_key("a"), ("a".into(), "KeyA".into()));
    assert_eq!(browser_key("é"), ("é".into(), String::new()));
}
#[test]
fn safe_link_schemes_only() {
    for url in [
        "https://example.org",
        "HTTP://example.org",
        "mailto:a@example.org",
    ] {
        assert!(allowed_url(url));
    }
    for url in [
        "javascript:alert(1)",
        "file:///etc/passwd",
        "data:text/html,x",
        "https://",
        "https://a\nb",
    ] {
        assert!(!allowed_url(url));
    }
}
#[test]
fn blitz_only_takes_copy_and_select_all() {
    assert!(browser_handles_key(&Keystroke::parse("ctrl-c").unwrap(), MessageRenderer::Blitz));
    assert!(browser_handles_key(&Keystroke::parse("ctrl-a").unwrap(), MessageRenderer::Blitz));
    for key in ["tab", "enter", "escape", "shift-down"] {
        assert!(!browser_handles_key(&Keystroke::parse(key).unwrap(), MessageRenderer::Blitz), "{key}");
    }
}

#[test]
fn application_shortcuts_do_not_reach_chromium() {
    assert!(browser_handles_key(&Keystroke::parse("ctrl-c").unwrap(), MessageRenderer::Chromium));
    assert!(browser_handles_key(&Keystroke::parse("ctrl-a").unwrap(), MessageRenderer::Chromium));
    for key in [
        "down", "up", "left", "right", "pageup", "pagedown", "home", "end",
    ] {
        assert!(!browser_handles_key(&Keystroke::parse(key).unwrap(), MessageRenderer::Chromium));
    }
    assert!(browser_handles_key(
        &Keystroke::parse("shift-down").unwrap(),
        MessageRenderer::Chromium
    ));
    assert!(browser_handles_key(&Keystroke::parse("tab").unwrap(), MessageRenderer::Chromium));
    assert!(browser_handles_key(&Keystroke::parse("enter").unwrap(), MessageRenderer::Chromium));
    assert!(!browser_handles_key(&Keystroke::parse("ctrl-r").unwrap(), MessageRenderer::Chromium));
    assert!(!browser_handles_key(&Keystroke::parse("ctrl-v").unwrap(), MessageRenderer::Chromium));
    assert!(!browser_handles_key(&Keystroke::parse("j").unwrap(), MessageRenderer::Chromium));
}

#[test]
fn options_restart_engine() {
    assert_ne!(
        document_hash("a", false, None),
        document_hash("a", true, None)
    );
    assert_ne!(
        document_hash("a", false, None),
        document_hash("a", false, Some(0x17242C))
    );
}

#[test]
fn auto_scroll_offset_moves_within_bounds_and_stops_at_edges() {
    assert_eq!(super::next_scroll_y(px(0.), px(500.), px(24.)), Some(px(-24.)));
    assert_eq!(super::next_scroll_y(px(-490.), px(500.), px(24.)), Some(px(-500.)));
    assert_eq!(super::next_scroll_y(px(-500.), px(500.), px(24.)), None);
    assert_eq!(super::next_scroll_y(px(-15.), px(500.), px(-24.)), Some(px(0.)));
    assert_eq!(super::next_scroll_y(px(0.), px(500.), px(-24.)), None);
}

#[test]
fn drag_position_clamps_to_viewport_and_advances_with_auto_scroll() {
    let viewport = Bounds::new(point(px(100.), px(100.)), size(px(600.), px(500.)));
    let bounds = Bounds::new(point(px(120.), px(100.)), size(px(560.), px(2000.)));

    // Dragging past the bottom edge clamps to the visible bottom rather than jumping offscreen.
    assert_eq!(
        super::drag_local_position(point(px(300.), px(780.)), bounds, Some(viewport), 2000),
        (180., 500.)
    );

    // One auto-scroll tick shifts the document up by 30px, extending selection 30px further.
    let scrolled = super::shifted_bounds(bounds, px(0.), px(-30.));
    assert_eq!(
        super::drag_local_position(point(px(300.), px(780.)), scrolled, Some(viewport), 2000),
        (180., 530.)
    );

    // Dragging past the top edge when scrolled down clamps to the visible top edge.
    let mid_scroll = super::shifted_bounds(bounds, px(0.), px(-400.));
    assert_eq!(
        super::drag_local_position(point(px(300.), px(20.)), mid_scroll, Some(viewport), 2000),
        (180., 400.)
    );

    // Once the bottom of the email is visible, dragging below it selects to the very end.
    let at_bottom = Bounds::new(point(px(120.), px(-1450.)), size(px(560.), px(2000.)));
    assert_eq!(
        super::drag_local_position(point(px(130.), px(700.)), at_bottom, Some(viewport), 2000),
        (560., 2000.)
    );

    // Once the top of the email is visible, dragging above it selects to the very beginning.
    let with_header = Bounds::new(point(px(120.), px(220.)), size(px(560.), px(2000.)));
    assert_eq!(
        super::drag_local_position(point(px(500.), px(50.)), with_header, Some(viewport), 2000),
        (0., 0.)
    );
}
