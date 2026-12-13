use super::{Actor, BrowserEvent, Result, TileKey, MAX_DOCUMENT_HEIGHT, MAX_DOCUMENT_WIDTH, TILE_LIMIT};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde_json::json;

pub const MIN_ZOOM: f32 = 0.65;
pub(crate) const OVERFLOW_SLACK: u32 = 8;
pub(crate) const TILE_WIDTH: u32 = 1024;
pub const TILE_HEIGHT: u32 = 512;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Fit {
    pub(super) zoom: f32,
    pub(super) width: u32,
}

pub(crate) fn wanted_tiles(rows: (u32, u32), columns: (u32, u32), document: (u32, u32), column_width: u32) -> Vec<TileKey> {
    let (top, bottom) = rows;
    let (width, height) = document;
    let end = bottom.saturating_add(TILE_HEIGHT).min(height);
    let start = top.saturating_sub(TILE_HEIGHT) / TILE_HEIGHT * TILE_HEIGHT;
    let first = columns.0.min(width.saturating_sub(1)) / column_width * column_width;
    let last = columns.1.min(width).max(first + 1);
    let lefts: Vec<u32> = (first..last).step_by(column_width as usize).collect();
    let middle = top / 2 + bottom / 2;
    let mut wanted: Vec<TileKey> = (start..end)
        .step_by(TILE_HEIGHT as usize)
        .flat_map(|t| lefts.iter().map(move |&left| TileKey { left, top: t }))
        .collect();
    wanted.sort_by_key(|key| ((key.top + TILE_HEIGHT / 2).abs_diff(middle), key.left));
    wanted.truncate(TILE_LIMIT);
    wanted
}

impl Actor {
    pub(super) fn measure_height(&mut self) -> Result<u32> {
        // Root scrollHeight has a viewport floor. Body geometry includes margins
        // and overflowing descendants without making short mail 900px tall.
        let zoom = self.zoom;
        let measured = self.cdp.eval(format!(r#"(()=>{{
            const b=document.body, r=b.getBoundingClientRect(), c=getComputedStyle(b), z={zoom};
            let h=Math.max(r.bottom+scrollY+parseFloat(c.marginBottom||0)*z,
                r.top+scrollY+(b.scrollHeight+parseFloat(c.marginBottom||0))*z);
            if(document.documentElement.scrollHeight>innerHeight)
                h=Math.max(h,document.documentElement.scrollHeight);
            return Math.ceil(h);
        }})()"#))?;
        Ok(measured.as_f64().unwrap_or(900.0).clamp(1.0, f64::from(MAX_DOCUMENT_HEIGHT)) as u32)
    }

    pub(super) fn fit_width(&mut self) -> Result<Fit> {
        let v = self.cdp.eval(format!(r#"(()=>{{
            let s=globalThis.overlookFitStyle;
            if(!s?.isConnected){{s=document.createElement('style');document.head.append(s);globalThis.overlookFitStyle=s;}}
            if(s.textContent)s.textContent='';
            const h=document.documentElement, natural=h.scrollWidth, view=h.clientWidth;
            if(natural<=view+{OVERFLOW_SLACK})return [1, view];
            const z=Math.floor(Math.max(view/natural,{MIN_ZOOM})*1000)/1000;
            s.textContent=`html{{zoom:${{z}}!important}}`;
            const applied=parseFloat(getComputedStyle(h).zoom)||1, after=h.scrollWidth;
            if(applied>=1 || after-Math.max(view,natural*applied)>(natural-view)/2){{s.textContent='';return [1, natural];}}
            return [applied, after>view+{OVERFLOW_SLACK} ? after : view];
        }})()"#))?;
        let zoom = v[0].as_f64().unwrap_or(1.0).clamp(0.05, 1.0) as f32;
        let width = v[1].as_f64().unwrap_or(0.0).clamp(f64::from(self.width), f64::from(MAX_DOCUMENT_WIDTH)) as u32;
        Ok(Fit { zoom, width })
    }

    pub(super) fn layout_change(&mut self) -> Result<Option<Fit>> {
        let fit = self.fit_width()?;
        let changed = fit != self.fit() || self.measure_height()? != self.document_height;
        Ok(changed.then_some(fit))
    }

    pub(super) fn fit(&self) -> Fit {
        Fit { zoom: self.zoom, width: self.document_width }
    }

    fn column_width(&self) -> u32 {
        self.width.max(TILE_WIDTH)
    }

    pub(super) fn refresh_layout(&mut self, emit: &impl Fn(BrowserEvent)) -> Result<()> {
        let fit = self.fit_width()?;
        self.apply_layout(fit, emit)
    }

    pub(super) fn apply_layout(&mut self, fit: Fit, emit: &impl Fn(BrowserEvent)) -> Result<()> {
        if self.dark {
            self.cdp.eval("globalThis.overlookApplyDarkPaper()".into())?;
        }
        self.zoom = fit.zoom;
        self.document_width = fit.width;
        self.document_height = self.measure_height()?;
        self.revision = self.revision.wrapping_add(1);
        self.tiles.clear();
        emit(BrowserEvent::TileInvalidate { revision: self.revision });
        emit(BrowserEvent::Layout {
            width: self.width,
            height: self.document_height,
            zoom: self.zoom,
            document_width: self.document_width,
        });
        self.schedule_tiles();
        Ok(())
    }

    pub(super) fn schedule_tiles(&mut self) {
        self.pending_tiles.clear();
        let wanted = wanted_tiles(self.visible, self.visible_x, (self.document_width, self.document_height), self.column_width());
        for t in wanted {
            if let Some(i) = self.tiles.iter().position(|cached| *cached == t) {
                self.tiles.remove(i);
                self.tiles.push_back(t);
            } else {
                self.pending_tiles.push_back(t);
            }
        }
    }

    pub(super) fn capture_next_tile(&mut self, emit: &impl Fn(BrowserEvent)) -> Result<()> {
        let Some(key) = self.pending_tiles.pop_front() else { return Ok(()); };
        let TileKey { left, top } = key;
        let height = TILE_HEIGHT.min(self.document_height.saturating_sub(top));
        let width = self.column_width().min(self.document_width.saturating_sub(left));
        if height == 0 || width == 0 { return Ok(()); }
        // Chromium hangs when a clip rounds below one physical pixel (e.g.
        // a 1-CSS-pixel tail at DPR 0.5). Pad the raster, not document geometry;
        // the native document surface clips the tiny padded remainder.
        let floor = (1.0 / self.scale).ceil() as u32;
        let height = height.max(floor);
        let width = width.max(floor);
        let result = self.cdp.call("Page.captureScreenshot", json!({
            "format":"png", "optimizeForSpeed":true, "fromSurface":true,
            "captureBeyondViewport":true,
            "clip":{"x":left,"y":top,"width":width,"height":height,"scale":1}
        }))?;
        let encoded = result["data"].as_str().ok_or("Missing Chromium tile")?;
        if encoded.len() > 24 * 1024 * 1024 { return Err("Browser tile size limit exceeded".into()); }
        let png = B64.decode(encoded).map_err(|_| "Invalid Chromium tile")?;
        self.tiles.push_back(key);
        if self.tiles.len() > TILE_LIMIT { self.tiles.pop_front(); }
        emit(BrowserEvent::Tile { png, view_width: self.width, left, width, height, top, revision: self.revision });
        Ok(())
    }

    pub(super) fn interaction_point(&mut self, doc_x: f64, doc_y: f64) -> Result<(f64, f64)> {
        let x = doc_x.clamp(0.0, f64::from(MAX_DOCUMENT_WIDTH));
        let y = doc_y.clamp(0.0, f64::from(MAX_DOCUMENT_HEIGHT));
        let v = self.cdp.eval(format!(r#"(()=>{{
            const x={x}, y={y};
            let left=scrollX, top=scrollY;
            if(y<top || y>=top+innerHeight) top=Math.max(0,y-innerHeight/2);
            if(x<left || x>=left+innerWidth) left=Math.max(0,x-innerWidth/2);
            if(left!==scrollX || top!==scrollY) scrollTo({{left,top,behavior:'instant'}});
            return [x-scrollX, y-scrollY];
        }})()"#))?;
        Ok((v[0].as_f64().unwrap_or(x), v[1].as_f64().unwrap_or(y)))
    }
}
