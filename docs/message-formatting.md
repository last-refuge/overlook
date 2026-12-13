# Message rendering and isolation

## Browser message surface

Received bodies now use an isolated, live Chromium document inside the native GPUI
shell. Chromium performs the actual HTML/CSS layout and supplies bounded 512-CSS-pixel
PNG tiles, decoded off the UI thread. The native reading pane owns scrolling and
its draggable scrollbar: ordinary wheel/trackpad motion translates cached textures,
without waiting for a browser frame. Uncached regions are captured incrementally;
large jumps can briefly show an unpainted region while its tiles arrive. Twelve tiles
per view, one active decode and revision guards bound storage and reject stale work.
Same-message reflow retains painted tiles until their replacements arrive, rather
than blanking the body. Consent/theme changes clear previous pixels; non-inline
attachment downloads do not reload the browser document.
A 2x browser backing surface preserves sharp text on supported HiDPI displays.
GPUI forwards document-relative pointer, selection and keyboard input to the live DOM;
Chromium root scrollbars are hidden. A document wider than the pane (by more than
8 CSS pixels) is shrunk to fit it with CSS `zoom` on the root, measured unzoomed on
every layout; the message header shows the percentage. Hit-testing stays in
viewport coordinates under root zoom, but `body.scrollHeight` stays unzoomed and
is scaled when measuring height. Overflow sized against the viewport (`width:100%`
plus padding) grows as the zoom shrinks, so a zoom that leaves the page wider than
scaling predicts by over half the original overflow is dropped and the page stays
at full size. The zoom reported is the one Chromium applied, which an email's inline
`!important` can override. Below `MIN_ZOOM` (65%) text gets too small, so the
document stays at 65%. Whatever still overflows by more than 8 CSS pixels, at any
zoom, is never cut off (8 pixels or less is clipped): the native body scrolls sideways (only the body, not the header), with a horizontal
scrollbar kept at the bottom of the visible part of the body rather than the end of
the message. The scrollbar shows while the pointer is over the body, so a mouse user
can find it, and fades out once the pointer leaves and scrolling stops. Left and
Right arrow keys scroll the wide messages that are on screen. The header badge says
"the smallest size" only at 65%. Wide documents are
captured in columns of at most 1024 CSS pixels (or the pane width, if wider),
keyed by left and top, and only the visible columns are requested, so tile memory
does not grow with the document's width. The engine never wants more tiles than
both caches hold (12), nearest the middle of the visible rows first so overscan is
cut before anything on screen, or the two would evict and recapture each other
forever. Twelve 512-pixel rows across two columns cover about 2,500 CSS pixels of
visible height; a taller reader scrolled across a column boundary leaves its top or
bottom strip blank. Chromium hit-tests only inside its own
viewport, so input scrolls it to the pointer's document point in both axes first;
tile captures are in document coordinates whatever its scroll. This is not a
static screenshot substitute or an external browser window. Cards, rounded links,
background panels, stylesheet cascade, responsive rules, tables and typography
are rendered by the browser rather than approximated by native text layout.

`overlook-core::browser::prepare_document` starts from stored original HTML, not
from the native sanitizer's lossy presentation projection. It preserves safe
inline/head CSS and actual HTML/body root attributes, while removing active
markup, event handlers, forms, embedded frames, metadata, base URLs, external
stylesheet links and unsafe resource schemes. Original HTML in SQLite is never
rewritten. Authored layout containers remain intact. Before browser sanitization,
`thread_history::prepare` can add a reversible Message history disclosure around
a quoted tail whose whitespace-normalized text, images and link targets exactly
match an earlier message in the conversation. Gmail/cite/Thunderbird/Yahoo quote
containers and Outlook reply headers are recognized. Unmatched history, changed
inline notes/resources, short ambiguous quotes and forwarded content stay visible.
All original content remains inside the disclosure; outgoing quotes, printing,
raw mail and stored bodies are unchanged. Preparation runs off the UI thread with
generation cancellation, parsing limits and a 64-message / 8 MiB thread budget.
CID image sources are normalized, then resolved from downloaded local attachment
parts into data URLs. Unresolved CIDs cannot fetch through the browser.

Reader, authored composer preview, outgoing quote preview and outbox use this
surface. Outgoing quote serialization still deliberately uses the existing safe
CSS subset: its preview shows that serialized quote, not an untouched original.
Native composer editing remains native. Printing still uses the separate safe
printing projection; it is not yet guaranteed to match the new inline surface.

## Defense in depth

- Chromium's sandbox remains enabled. No `--no-sandbox`, debugging TCP port or
  ordinary user browser profile is used. Each view has a private pipe, incognito
  context and ephemeral, permission-restricted profile/home/cache directory.
- Scripts are disabled by the engine before mail is loaded. Source scripts and
  event handlers are also removed. Fixed trusted CDP controller expressions only
  measure layout, selection and links; untrusted email JavaScript never runs.
- A restrictive CSP is installed before authored markup. CSP is defense in depth,
  **not** the resource-consent gate.
- All browser requests are intercepted. Chromium requests are never continued.
  Without consent, external images, fonts, CSS backgrounds and other resources
  are blocked. With consent, only bounded anonymous HTTP(S) GET image/font/style
  fetching is eligible; no user cookies, authentication or referrer are forwarded.
  Private/local destinations are rejected by the actual connector resolver. Up to
  five anonymous redirects are followed with per-hop URL validation; private targets,
  credentials, unsafe schemes, loops and HTTPS downgrades remain blocked. Protocol-relative
  resource URLs are normalized to HTTPS; arbitrary relative paths remain unsupported.
  Two bounded fetching workers per view keep network waits off the input/render actor.
- Browser-side DNS/proxy restrictions additionally constrain accidental requests.
  Frames, document navigation, downloads and popups are isolated. External links
  are handed to the native shell only after real user interaction; live anchor
  targets are rewritten to inert links. This can affect href-value CSS selectors
  and internal fragment links.
- Chromium uses a short 0700 private runtime/profile directory in `/dev/shm`,
  also its child-only `TMPDIR`. It does not inherit a quota-exhausted `/tmp` or a
  deep project temp path; the latter can exceed Chromium's Unix socket limit.
  The launcher does not force shared-memory/font buffers onto `/tmp`.
- Four live browser views maximum, reserving slots for composer previews and
  prioritizing the latest message and reply source. Other expanded messages use
  their full native text part when present; HTML-only messages offer Read message
  to open the complete browser body. Process RSS is polled with a 2 GiB watchdog per
  view (not a hard cgroup memory limit). HTML, response bodies, queues and frames
  are bounded. Document display height is capped at 100,000 CSS pixels; the stored
  original is unchanged. Closing/collapsing a view cancels its worker, reaps subprocesses and
  removes its private profile. Optional failed or cancelled resources do not hide the document.
  Capture clips are padded to at least one physical pixel to avoid Chromium's
  subpixel-tail capture timeout; padding is clipped by the native document surface.
  On engine failure, available rendered tiles remain as an explicitly frozen preview
  with a privacy-safe error code and **Retry**. Raw engine diagnostics are never shown;
  retry preserves the prepared document, theme and resource-consent setting.
- Remote consent remains an explicit per-message choice or the global **Remote
  content** preference. The legacy persisted preference key remains compatible.

Email paper defaults to white with dark text (**Light paper**). In a dark theme,
**Settings → General → Appearance → Message body** (**Match theme**) and the reading
pane's sun/moon button switch message bodies between light paper and the theme's dark
colors; switching the theme in Settings (or the desktop theme, when following the system)
re-renders open messages in the updated colors. The choice is saved across messages and
windows.
Chromium uses the chosen color scheme for message HTML. In dark mode, flat white and
near-black sections take on the theme's background, with an outline and the same padding
as light paper. Native gutters, plain text, and loading and fallback content use matching
colors. Compose previews, reply quote previews, and Outbox previews use light
paper. Fonts depend on installed system fonts and consent for authored remote
fonts.
Animation/transition playback is suppressed. Full DOM accessibility
bridging is not implemented yet.

## Runtime and packaging

Formatted message bodies need a Chromium-based browser. Overlook uses the first it finds:

1. `OVERLOOK_BROWSER_BIN`, if set. It must be an absolute path to an executable file. A
   path that does not qualify is reported as missing; it is never quietly replaced by
   another browser.
2. On PATH: `chromium`, `chromium-browser`, `google-chrome`, `google-chrome-stable`,
   `brave-browser`, `brave-browser-stable`, `brave`, `microsoft-edge`,
   `microsoft-edge-stable`, `vivaldi`, `vivaldi-stable`. Only absolute PATH entries are
   searched, and only executable files count: an empty or relative entry cannot make
   Overlook run a same-named file from its working directory.
3. On macOS: `Chromium`, `Google Chrome`, `Brave Browser`, `Microsoft Edge` and `Vivaldi`
   app bundles (`<name>.app/Contents/MacOS/<name>`) in `/Applications`, then
   `~/Applications`. Apps started from the Finder do not see shell environment variables,
   so `OVERLOOK_BROWSER_BIN` mainly helps when Overlook is started from a terminal.

Overlook runs it headless, with its own empty profile and the isolation described above.
It never touches that browser's ordinary profile. Managed policies that a vendor build reads
from its own system directory (for example a proxy set by an organization) can still apply;
request interception and the resolver rules remain in force. The Arch package depends on
`chromium`.

Detection runs off the UI thread: once when a window opens, then every 30 seconds while no
browser has been found, and whenever **Retry** is pressed. Rendering only reads the last
result.

### Explicit plain-text fallback

When no browser is found, received messages stay readable, drawn natively as plain text.
A sender's own text/plain part is shown as written. Otherwise, including when the stored
text is only the HTML's text with its links lost, the HTML is converted again in the
background (the text part or snippet shows meanwhile). In that conversion an http(s) or
mailto link keeps its target after its label, as `Reset password (https://…)`, unless
the label already shows it. Scripts, data, file and relative targets are dropped. HTML
beyond the parser's limits (4 MiB or 50,000 tags) shows the snippet with a note that the
message is too large to show as plain text, never a blank body. A banner on every
message with HTML says this is a simplified view because no Chromium-based browser was
found. It explains how to install one or set `OVERLOOK_BROWSER_BIN`, and offers **Retry**,
which looks for a browser again and says so if there is still none. The reading pane's
plain-text button is highlighted and disabled, with a tooltip giving the reason.
The fallback is always announced. It is separate from the native text shown for expanded
messages beyond the four live browser views (see above), and it never uses the lossy native
HTML projection. Overlook does not disable the sandbox to work around an installation
failure. Compose previews, quote previews and Outbox previews still need the browser.
Without one, they show the missing-browser error and **Retry**.

### Reading as plain text by choice

**Settings → Mail → Reading → Read messages as plain text**, and the reading pane's **Show
messages as plain text** button, show every message in a conversation (received or sent) as
native plain text. In this mode no window keeps a browser for reading: switching it on
releases the reading views' Chromium processes in every open window, cancels pending
pre-renders, keeps no spare warm Chromium processes and skips background pre-rendering.
Messages with HTML show a short note and a **Show formatted** button. Inline images are
listed as attachments instead of being embedded. Remote content is never fetched. The
choice is saved across messages and windows.

### Experimental Blitz renderer

**Settings → Mail → Reading → Message renderer** chooses between **Chromium** (the default)
and **Blitz (experimental)**. Blitz lays out and paints the same prepared document inside
Overlook, one worker thread per document, and hands the reading pane the same 512-CSS-pixel
tiles, so scrolling, tile caching and pre-rendering behave as with Chromium. Wide mail is
fitted the same way: zoomed out to at most 65%, then scrolled sideways. No browser
process starts and no Chromium-based browser is needed; the warm Chromium pool is paused.
Inline `data:` images (including resolved CID attachments) are drawn. Remote images, fonts
and stylesheets follow the same consent decision as Chromium and go through the same
anonymous fetcher (HTTPS only, public addresses, bounded redirects, allowed content types,
per-message request and byte budgets); every other scheme is refused. Bodies always use
light paper, and the dark message body toggle is hidden, because the dark-paper adjustment
is Chromium-only. Resizing re-lays out the same document without fetching again. Link clicks
go through the same allow-list as Chromium. Drag selection, Select All, Copy (one line per
rendered block, hidden text left out) and the context menu work; other keys such as Tab and
Enter go to the app rather than the message.
Known differences: blocked images show no alt text, some centred tables are left-aligned,
`<caption>` is not drawn, and list indentation can differ. Switching renderer re-renders
open messages. Reading as plain text still takes priority.

## Validation

All fixtures are synthetic. Never commit or export private mailbox bodies,
tracking URLs, authentication material or screenshots of private messages.

```sh
cargo test --workspace
cargo test -p overlook browser_ -- --include-ignored --test-threads=1
CARGO_TARGET_DIR="$PWD/target" cargo test --manifest-path vendor/gpui-base/Cargo.toml --lib --features test-support
cargo build -p overlook
git diff --check
```

Core browser tests cover inert markup, preserved stylesheet/table/root semantics,
CID normalization, CSS URL safety and the CSP envelope. Real Chromium tests cover
script suppression, live styles/geometry, selection, wheel input, link dispatch,
HiDPI dimensions, full-document tile coordinates/cache eviction, real consented image decoding,
redirect/private-target handling, slow-fetch responsiveness, request interception and
subprocess/profile cleanup. Visual
review at multiple widths/scales and light/dark modes remains necessary: passing
structural tests alone does not prove an Outlook/reference-perfect result.

## Native pipeline retained for other uses

The [native formatting contract](../vendor/gpui-base/HTML_FORMATTING.md) documents
native Markdown/editor and legacy safe presentation behavior. Native regressions
fixed during this work include paragraph state identity (independent HTML blocks
must not overwrite one another's retained layouts), terminal break-only line-box
semantics, and Unicode MIME alternatives. Full-frame Linux font tests cover those
fixes. The prior aggregate audit established cleaning/reader DOM stability, not
visual fidelity; it was never evidence that native text layout could reproduce
browser containers.

Quoted CID images still need a dedicated outgoing MIME attachment lifecycle:
keeping a CID URL or displaying a locally resolved image does not make it available
to recipients. No theme or display change mutates the stored original or outgoing
message content.
