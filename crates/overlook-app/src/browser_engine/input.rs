use super::{safe_link, Actor, BrowserEvent, Input, Result, MAX_DOCUMENT_HEIGHT, MAX_DOCUMENT_WIDTH, MAX_VIEW_WIDTH};
use serde_json::json;
use std::time::{Duration, Instant};

impl Actor {
    /// Reports scrollability and whether the dark document changed its hover target.
    pub(super) fn update_pointer_state(&mut self, x: f64, y: f64, emit: &impl Fn(BrowserEvent)) -> Result<bool> {
        let args = json!([x, y]);
        let state = self.cdp.eval(format!(r#"(([x,y])=>{{
            const s=[false,false,false,false];
            const add=(e)=>{{if(!e)return;const c=getComputedStyle(e),root=e===document.scrollingElement;
                if(root||/auto|scroll/.test(c.overflowY)){{s[0] ||= e.scrollTop>1;s[1] ||= e.scrollTop+e.clientHeight<e.scrollHeight-1;}}
                if(root||/auto|scroll/.test(c.overflowX)){{s[2] ||= e.scrollLeft>1;s[3] ||= e.scrollLeft+e.clientWidth<e.scrollWidth-1;}}
            }};
            let e=document.elementFromPoint(x,y);
            if (globalThis.overlookPaperHasHover) {{
                s.push(e !== globalThis.overlookPaperHoverTarget);
                globalThis.overlookPaperHoverTarget = e;
            }}
            for(let i=0;e&&i<256;i++,e=e.parentElement)add(e);
            add(document.scrollingElement);return s;
        }})({args})"#))?;
        emit(BrowserEvent::Scrollability {
            up: state[0].as_bool().unwrap_or(false),
            down: state[1].as_bool().unwrap_or(false),
            left: state[2].as_bool().unwrap_or(false),
            right: state[3].as_bool().unwrap_or(false),
        });
        Ok(state[4].as_bool().unwrap_or(false))
    }

    pub(super) fn anchor(&mut self, x: f64, y: f64) -> Result<Option<String>> {
        let args = json!([x, y]);
        let v = self.cdp.eval(format!("(([x,y])=>document.elementFromPoint(x,y)?.closest('a,area')?.getAttribute('data-overlook-link')||'')({args})"))?;
        Ok(v.as_str().filter(|s| safe_link(s)).map(str::to_owned))
    }
    /// Whether the input changed the page enough to regenerate its tiles.
    pub(super) fn input(&mut self, input: Input, emit: &impl Fn(BrowserEvent)) -> Result<bool> {
        let repaint = matches!(&input, Input::Resize(..) | Input::EnableRemote | Input::Key(..) | Input::SelectAll)
            || matches!(&input, Input::Mouse(kind, _, _, _, buttons, _) if kind != "mouseMoved" || *buttons != 0);
        match input {
            Input::VisibleRange(top, bottom) => {
                let range = (top.min(MAX_DOCUMENT_HEIGHT), bottom.max(top).min(MAX_DOCUMENT_HEIGHT));
                if range != self.visible {
                    self.visible = range;
                    self.schedule_tiles();
                }
            }
            Input::VisibleColumns(left, right) => {
                let range = (left.min(MAX_DOCUMENT_WIDTH), right.max(left).min(MAX_DOCUMENT_WIDTH));
                if range != self.visible_x {
                    self.visible_x = range;
                    self.schedule_tiles();
                }
            }
            Input::ForgetTile(key, revision) => {
                if revision == self.revision {
                    self.tiles.retain(|t| *t != key);
                    self.schedule_tiles();
                }
            }
            Input::Resize(w, _h, s) => {
                self.width = w.clamp(1, MAX_VIEW_WIDTH);
                self.cap = 900;
                self.scale = if s.is_finite() {
                    s.clamp(0.5, 2.0)
                } else {
                    1.0
                };
                self.height = 900;
                self.metrics()?;
            }
            Input::EnableRemote => {
                if self.allow_remote {
                    return Ok(false);
                }
                self.allow_remote = true;
                self.requests = 0;
                self.resource_bytes = 0;
                self.resource_failed = false;
                self.resource_error_reported = false;
                self.resource_cache.clear();
                let html = self.last_html.clone();
                let dark_paper = self.dark_paper;
                self.load(&html, dark_paper)?;
            }
            Input::Mouse(kind, x, y, button, buttons, count) => {
                if !x.is_finite()
                    || !y.is_finite()
                    || !matches!(
                        kind.as_str(),
                        "mousePressed" | "mouseReleased" | "mouseMoved"
                    )
                    || !matches!(
                        button.as_str(),
                        "none" | "left" | "middle" | "right" | "back" | "forward"
                    )
                {
                    return Ok(false);
                }
                // Blink needs the held button as well as its buttons mask for
                // drag selection. A hover-style `button:none` with buttons:1
                // silently produces no selection, even though presses work.
                let button = if kind == "mouseMoved" && button == "none" {
                    match buttons & 31 {
                        b if b & 1 != 0 => "left",
                        b if b & 2 != 0 => "right",
                        b if b & 4 != 0 => "middle",
                        b if b & 8 != 0 => "back",
                        b if b & 16 != 0 => "forward",
                        _ => "none",
                    }
                } else { button.as_str() };
                // A pointer leaving the native surface has no document coordinate.
                let (viewport_x, viewport_y) = if x < 0. && y < 0. { (x, y) } else { self.interaction_point(x, y)? };
                self.pointer = (viewport_x, viewport_y);
                if kind == "mousePressed" && button == "left" {
                    self.pressed = self.anchor(viewport_x, viewport_y)?.map(|url| (url, x, y, Instant::now()));
                }
                if kind == "mouseReleased" && button == "left" {
                    if let Some((url, px, py, when)) = self.pressed.take() {
                        if when.elapsed() < Duration::from_secs(2)
                            && (x - px).abs() < 5.0
                            && (y - py).abs() < 5.0
                            && self.anchor(viewport_x, viewport_y)?.as_ref() == Some(&url)
                        {
                            emit(BrowserEvent::Link(url));
                        }
                    }
                }
                self.cdp.call("Input.dispatchMouseEvent", json!({"type":kind,"x":viewport_x,"y":viewport_y,"button":button,"buttons":buttons & 31,"clickCount":count.min(3)}))?;
                if self.dark {
                    return Ok(self.update_pointer_state(viewport_x, viewport_y, emit)? || repaint);
                }
            }
            // The native pane exclusively owns scrolling; never dispatch root wheels.
            Input::Scroll(..) => {}
            Input::Key(kind, key, code, modifiers, text) => {
                if !matches!(kind.as_str(), "keyDown" | "keyUp" | "rawKeyDown" | "char") {
                    return Ok(false);
                }
                if key == "Enter" && matches!(kind.as_str(), "keyDown" | "rawKeyDown") {
                    let v = self.cdp.eval("document.activeElement?.closest('a,area')?.getAttribute('data-overlook-link')||''".into())?;
                    if let Some(url) = v.as_str().filter(|s| safe_link(s)) {
                        emit(BrowserEvent::Link(url.into()));
                        return Ok(false);
                    }
                }
                // Clipboard shortcuts are host-only; never touch system clipboard.
                if modifiers & (2 | 4) != 0 && key.eq_ignore_ascii_case("c") {
                    if kind != "keyUp" {
                        self.selection(emit)?;
                    }
                    return Ok(false);
                }
                if modifiers & (2 | 4) != 0 && key.eq_ignore_ascii_case("a") {
                    if kind != "keyUp" {
                        self.select_all()?;
                    }
                    return Ok(repaint);
                }
                let virtual_key = match key.as_str() {
                    "Tab" => 9, "Enter" => 13, "Escape" => 27,
                    "PageUp" => 33, "PageDown" => 34, "End" => 35, "Home" => 36,
                    "ArrowLeft" => 37, "ArrowUp" => 38, "ArrowRight" => 39, "ArrowDown" => 40,
                    _ => 0,
                };
                let mut p = json!({"type":kind,"key":key,"code":code,"modifiers":modifiers & 15,"windowsVirtualKeyCode":virtual_key});
                if let Some(text) = text {
                    p["text"] = json!(text);
                } else if kind == "keyDown" && key == "Enter" && modifiers & 7 == 0 {
                    // Chromium's default summary/button activation needs the
                    // Enter character as well as the physical key code.
                    p["text"] = json!("\r");
                }
                self.cdp.call("Input.dispatchKeyEvent", p)?;
                if kind != "keyUp" && (key == "Tab" || modifiers & 8 != 0) {
                    let selected = modifiers & 8 != 0 && key != "Tab";
                    let rect = self.cdp.eval(format!(r#"(()=>{{
                        let r; const s=getSelection();
                        if({selected} && s?.focusNode){{const p=document.createRange();p.setStart(s.focusNode,s.focusOffset);p.collapse(true);r=p.getBoundingClientRect();if(!r.height)r=(s.focusNode.nodeType===1?s.focusNode:s.focusNode.parentElement)?.getBoundingClientRect();}}
                        else {{const e=document.activeElement;if(e&&e!==document.body)r=e.getBoundingClientRect();}}
                        return r?[Math.max(0,Math.floor(r.top+scrollY)),Math.max(0,Math.ceil(r.bottom+scrollY))]:null;
                    }})()"#))?;
                    if let (Some(top), Some(bottom)) = (rect[0].as_u64(), rect[1].as_u64()) {
                        emit(BrowserEvent::Reveal { top: top.min(100_000) as u32, bottom: bottom.min(100_000) as u32 });
                    }
                }
            }
            Input::Copy => self.selection(emit)?,
            Input::SelectAll => self.select_all()?,
            Input::ContextMenu { x, y, request_id } => {
                if !x.is_finite() || !y.is_finite() {
                    return Ok(false);
                }
                self.context_menu(x, y, request_id, emit)?;
            }
        }
        Ok(repaint)
    }
    pub(super) fn context_menu(
        &mut self,
        x: f64,
        y: f64,
        request_id: u64,
        emit: &impl Fn(BrowserEvent),
    ) -> Result<()> {
        let (viewport_x, viewport_y) = self.interaction_point(x, y)?;
        let args = json!([viewport_x, viewport_y]);
        let state = self.cdp.eval(format!(
            r#"(([x,y])=>{{
                const sel=String(getSelection()||'');
                const body=document.body;
                const text=body?(body.innerText||body.textContent||''):'';
                const link=document.elementFromPoint(x,y)?.closest('a,area')?.getAttribute('data-overlook-link')||'';
                return [sel.length>0,text.trim().length>0,link];
            }})({args})"#
        ))?;
        let has_selection = state[0].as_bool().unwrap_or(false);
        let has_content = state[1].as_bool().unwrap_or(false);
        let link_url = state[2]
            .as_str()
            .filter(|s| safe_link(s))
            .map(str::to_owned);
        emit(BrowserEvent::ContextMenu {
            request_id,
            has_selection,
            has_content,
            link_url,
        });
        Ok(())
    }
    pub(super) fn selection(&mut self, emit: &impl Fn(BrowserEvent)) -> Result<()> {
        let v = self
            .cdp
            .eval("String(getSelection()||'').slice(0,1048576)".into())?;
        emit(BrowserEvent::Selection(v.as_str().unwrap_or("").into()));
        Ok(())
    }
    pub(super) fn select_all(&mut self) -> Result<()> {
        self.cdp.eval("(()=>{const r=document.createRange();r.selectNodeContents(document.body);const s=getSelection();s.removeAllRanges();s.addRange(r);return true})()".into())?;
        Ok(())
    }
}
