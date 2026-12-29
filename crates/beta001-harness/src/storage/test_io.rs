//! One-shot, thread-local failures on real temporary files.
use super::*;
thread_local! { static FAULT: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) }; }
fn trip(point: &str) -> bool {
    FAULT.with(|x| {
        if *x.borrow() == point {
            x.borrow_mut().clear();
            true
        } else {
            false
        }
    })
}
fn fail() -> std::io::Error {
    std::io::Error::other("os4-injected")
}
impl CommitLogWriter {
    pub(in crate::storage) fn inject(&mut self, point: &str, limit: u64) {
        if point == "length" {
            self.max_payload_bytes = limit;
        } else {
            FAULT.with(|x| *x.borrow_mut() = point.to_string())
        }
    }
}
pub(super) struct Meter<'a> {
    pub(super) file: &'a mut File,
    pub(super) writes: usize,
}
impl Seek for Meter<'_> {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        if trip("seek") {
            return Err(fail());
        }
        self.file.seek(pos)
    }
}
impl Write for Meter<'_> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if trip("partial") {
            let count = self.file.write(&data[..3])?;
            FAULT.with(|x| *x.borrow_mut() = "write1".to_owned());
            Ok(count)
        } else {
            self.writes += 1;
            if trip(&format!("write{}", self.writes)) {
                return Err(fail());
            }
            self.file.write(data)
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        if trip("flush") {
            return Err(fail());
        }
        self.file.flush()
    }
}
impl Meter<'_> {
    pub(super) fn sync_all(&self) -> std::io::Result<()> {
        if trip("sync") {
            return Err(fail());
        }
        self.file.sync_all()
    }
}
