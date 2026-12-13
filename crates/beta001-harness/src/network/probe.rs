//! Test-only observation and deterministic scheduling. No policy overrides.
use std::sync::{
    mpsc::{sync_channel, Receiver, SyncSender},
    Mutex,
};
use std::time::Instant;

struct Pause {
    where_: &'static str,
    reached: SyncSender<()>,
    resume: Receiver<()>,
}

#[derive(Default)]
pub(crate) struct Probe {
    pub time: Mutex<Option<Instant>>,
    pub events: Mutex<Vec<&'static str>>,
    pause: Mutex<Option<Pause>>,
}
impl Probe {
    pub fn record(&self, event: &'static str) {
        self.events.lock().unwrap().push(event);
    }
    pub fn stop_at(&self, where_: &'static str) -> (Receiver<()>, SyncSender<()>) {
        let (reached, rx) = sync_channel(0);
        let (tx, resume) = sync_channel(0);
        *self.pause.lock().unwrap() = Some(Pause {
            where_,
            reached,
            resume,
        });
        (rx, tx)
    }
    pub fn boundary(&self, place: &str) {
        let mut pause = self.pause.lock().unwrap();
        if pause.as_ref().is_some_and(|p| p.where_ == place) {
            let p = pause.take().unwrap();
            drop(pause);
            p.reached.send(()).unwrap();
            p.resume.recv().unwrap();
        }
    }
}
