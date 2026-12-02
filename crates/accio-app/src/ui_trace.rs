//! Opt-in UI timing capture. Buffer in memory so measurement never writes on the input path.

use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone)]
struct Shot {
    query: String,
    busy: bool,
    result: usize,
    total: usize,
    search_ms: f64,
}

pub struct Trace {
    path: std::path::PathBuf,
    start: Instant,
    stages: Vec<(&'static str, f64)>,
    frames: Vec<String>,
    last: Option<(String, usize)>,
}

fn now_ms() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64() * 1000.0
}

impl Trace {
    pub fn from_env() -> Option<Self> {
        std::env::var_os("ACCIO_UI_TRACE").map(|path| Self {
            path: path.into(), start: Instant::now(), stages: Vec::new(), frames: Vec::new(), last: None,
        })
    }

    pub fn begin(&mut self, raw: &egui::RawInput) {
        for event in &raw.events {
            if let egui::Event::Screenshot { user_data, .. } = event {
                if let Some(shot) = user_data.data.as_ref().and_then(|d| d.downcast_ref::<Shot>()) {
                    // Screenshot replies arrive on the next UI turn, after rendering and swap.
                    self.record("rendered", shot, 0.0, "");
                }
            }
        }
        self.start = Instant::now();
        self.stages.clear();
    }

    pub fn mark(&mut self, stage: &'static str) {
        self.stages.push((stage, self.start.elapsed().as_secs_f64() * 1000.0));
    }

    fn record(&mut self, kind: &str, shot: &Shot, elapsed: f64, stages: &str) {
        if self.frames.len() >= 100_000 { return; }
        self.frames.push(format!("{:.3}\t{elapsed:.3}\t{}\t{}\t{}\t{}\t{:.3}\t{stages}\t{kind}\n",
            now_ms(), shot.query.replace(['\t', '\r', '\n'], " "), shot.busy, shot.result, shot.total, shot.search_ms));
    }

    pub fn finish(&mut self, ctx: &egui::Context, query: &str, busy: bool, result: usize, total: usize, search_ms: f64) {
        let shot = Shot { query: query.to_owned(), busy, result, total, search_ms };
        let stages = self.stages.iter().map(|(k, v)| format!("{k}={v:.3}")).collect::<Vec<_>>().join(",");
        self.record("update", &shot, self.start.elapsed().as_secs_f64() * 1000.0, &stages);
        if self.last.as_ref().is_none_or(|(q, r)| q != query || *r != result) {
            self.last = Some((query.to_owned(), result));
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::new(shot)));
        }
    }
}

impl Drop for Trace {
    fn drop(&mut self) {
        use std::io::Write;
        let result = (|| -> std::io::Result<()> {
            let mut out = std::io::BufWriter::new(std::fs::File::create(&self.path)?);
            writeln!(out, "time_ms\tframe_ms\tquery\tbusy\tresult\ttotal\tsearch_ms\tstages\tkind")?;
            for frame in &self.frames { out.write_all(frame.as_bytes())?; }
            out.flush()
        })();
        if let Err(e) = result { log::warn!("UI trace: {e}"); }
    }
}
