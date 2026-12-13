mod paint;
mod resources;
mod text;
mod worker;

use std::{
    collections::VecDeque,
    sync::{
        mpsc::{self, Sender},
        Arc, Mutex,
    },
    thread,
};

use crate::browser_engine::{BrowserEvent, TileKey};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MouseKind {
    Pressed,
    Released,
    Moved,
}

#[derive(Debug)]
enum Command {
    Resize { width: u32, scale: f64 },
    EnableRemote,
    ResourcesLoaded,
    VisibleRange { top: u32, bottom: u32 },
    VisibleColumns { left: u32, right: u32 },
    ForgetTile { key: TileKey, revision: u64 },
    Mouse { kind: MouseKind, x: f64, y: f64, primary: bool, buttons: u32 },
    CopySelection,
    SelectAll,
    ContextMenu { x: f64, y: f64, request_id: u64 },
}

type Wake = Box<dyn Fn() + Send + Sync>;

const WORKER_STACK_BYTES: usize = 32 * 1024 * 1024;

#[derive(Default)]
struct Outbox {
    events: Mutex<VecDeque<BrowserEvent>>,
    wake: Mutex<Option<Wake>>,
}

impl Outbox {
    fn emit(&self, event: BrowserEvent) {
        self.events.lock().expect("blitz event queue poisoned").push_back(event);
        self.wake();
    }

    fn wake(&self) {
        if let Some(wake) = self.wake.lock().expect("blitz waker poisoned").as_ref() {
            wake();
        }
    }
}

#[derive(Clone)]
pub struct BlitzHandle {
    commands: Arc<Sender<Command>>,
    outbox: Arc<Outbox>,
}

impl BlitzHandle {
    pub fn new_sized(html: String, allow_remote: bool, size: Option<(u32, f64)>) -> Self {
        let (commands, inbox) = mpsc::channel();
        let commands = Arc::new(commands);
        let wake = Arc::downgrade(&commands);
        let outbox = Arc::new(Outbox::default());
        let worker_outbox = outbox.clone();
        let spawned = thread::Builder::new()
            .name("blitz-document".into())
            .stack_size(WORKER_STACK_BYTES)
            .spawn(move || worker::run(html, allow_remote, size, inbox, wake, &worker_outbox));
        if spawned.is_err() {
            outbox.emit(BrowserEvent::Error("Cannot start Blitz renderer".into()));
        }
        Self { commands, outbox }
    }

    fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }

    pub fn resize(&self, width: u32, _max_height: u32, scale: f64) {
        self.send(Command::Resize { width, scale });
    }

    pub fn enable_remote(&self) {
        self.send(Command::EnableRemote);
    }

    pub fn forget_tile(&self, key: TileKey, revision: u64) {
        self.send(Command::ForgetTile { key, revision });
    }

    pub fn visible_columns(&self, left: u32, right: u32) {
        self.send(Command::VisibleColumns { left, right });
    }

    pub fn visible_range(&self, top: u32, bottom: u32) {
        self.send(Command::VisibleRange { top, bottom });
    }

    pub fn mouse(&self, kind: &str, x: f64, y: f64, button: &str, buttons: u32, _click_count: u32) {
        let kind = match kind {
            "mousePressed" => MouseKind::Pressed,
            "mouseReleased" => MouseKind::Released,
            "mouseMoved" => MouseKind::Moved,
            _ => return,
        };
        if x.is_finite() && y.is_finite() {
            self.send(Command::Mouse { kind, x, y, primary: button == "left", buttons });
        }
    }

    pub fn copy_selection(&self) {
        self.send(Command::CopySelection);
    }

    pub fn select_all(&self) {
        self.send(Command::SelectAll);
    }

    pub fn context_menu(&self, x: f64, y: f64, request_id: u64) {
        self.send(Command::ContextMenu { x, y, request_id });
    }

    pub fn on_event(&self, wake: impl Fn() + Send + Sync + 'static) {
        *self.outbox.wake.lock().expect("blitz waker poisoned") = Some(Box::new(wake));
        if !self.outbox.events.lock().expect("blitz event queue poisoned").is_empty() {
            self.outbox.wake();
        }
    }

    pub fn drain_events(&self) -> Vec<BrowserEvent> {
        self.outbox.events.lock().expect("blitz event queue poisoned").drain(..).collect()
    }
}

#[cfg(test)]
mod tests;
