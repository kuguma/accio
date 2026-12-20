//! プレビューペイン（Alt+P）。選択ファイルの画像またはテキスト先頭をワーカースレッドで読み、UI は結果を描くだけ。

use arc_swap::ArcSwapOption;
use parking_lot::{Condvar, Mutex};
use std::sync::Arc;

pub enum Content {
    Image { size: [usize; 2], rgba: Vec<u8> },
    Text(String),
    Info(String),
}

pub struct Loaded {
    pub path: String,
    pub content: Content,
}

type PreviewJob = (u64, String, bool);

pub struct Previewer {
    generation: Arc<Mutex<u64>>,
    pub result: Arc<ArcSwapOption<Loaded>>,
    tx: crossbeam_channel::Sender<PreviewJob>,
    pending: crossbeam_channel::Receiver<PreviewJob>,
}

const MAX_IMAGE_BYTES: u64 = 64 << 20;
const TEXT_BYTES: usize = 16 << 10;

impl Previewer {
    pub fn new(repaint: Arc<dyn Fn() + Send + Sync>) -> Self {
        let (tx, pending) = crossbeam_channel::bounded::<PreviewJob>(1);
        let generation = Arc::new(Mutex::new(0));
        let result = Arc::new(ArcSwapOption::empty());
        // One slow decoder need not stall a subsequent selection. Queued
        // work, however, is useful only for the latest selected row.
        for _ in 0..2 {
            let jobs = pending.clone();
            let current = generation.clone();
            let out = result.clone();
            let repaint = repaint.clone();
            std::thread::spawn(move || {
                while let Ok((id, path, is_dir)) = jobs.recv() {
                    let content = load(&path, is_dir);
                    let guard = current.lock();
                    if *guard == id {
                        out.store(Some(Arc::new(Loaded { path, content })));
                        drop(guard);
                        repaint();
                    }
                }
            });
        }
        Self { tx, pending, generation, result }
    }

    pub fn request(&self, path: String, is_dir: bool) {
        let mut generation = self.generation.lock();
        *generation += 1;
        let _ = self.pending.try_recv();
        self.result.store(None);
        let _ = self.tx.try_send((*generation, path, is_dir));
    }

    pub fn clear(&self) {
        *self.generation.lock() += 1;
        let _ = self.pending.try_recv();
        self.result.store(None);
    }
}

/// 検証用の入口。
pub fn load_for_probe(path: &str) -> Content {
    let is_dir = std::path::Path::new(path).is_dir();
    load(path, is_dir)
}

/// サムネイル読み込み（非同期）。`request` で頼み、`take` で出来上がった分を受け取る。
/// (パス, 復号した RGBA 画像 (サイズ, 画素) / 失敗なら None)
type Job = (String, u32);
pub type ThumbResult = (Job, Option<([usize; 2], Vec<u8>)>);

#[derive(Default)]
struct View {
    waiting: std::collections::VecDeque<Job>,
    running: std::collections::HashSet<Job>,
    closed: bool,
}

pub struct Thumbs {
    view: Arc<(Mutex<View>, Condvar)>,
    rx: crossbeam_channel::Receiver<ThumbResult>,
}

impl Thumbs {
    pub fn new(repaint: Arc<dyn Fn() + Send + Sync>) -> Self {
        let view = Arc::new((Mutex::new(View::default()), Condvar::new()));
        const WORKERS: usize = 4;
        let (done_tx, rx) = crossbeam_channel::bounded(WORKERS);
        for _ in 0..WORKERS {
            let view = view.clone();
            let done_tx = done_tx.clone();
            let repaint = repaint.clone();
            std::thread::spawn(move || loop {
                let (lock, cv) = &*view;
                let (path, size) = {
                    let mut state = lock.lock();
                    loop {
                        if state.closed { return; }
                        if let Some(job) = state.waiting.pop_front() {
                            if state.running.insert(job.clone()) { break job; }
                        } else {
                            cv.wait(&mut state);
                        }
                    }
                };
                let r = std::fs::metadata(&path).ok().filter(|m| m.len() <= MAX_IMAGE_BYTES).and_then(|_| image::open(&path).ok()).map(|img| {
                    let t = img.thumbnail(size, size).to_rgba8();
                    ([t.width() as usize, t.height() as usize], t.into_raw())
                });
                if done_tx.send(((path, size), r)).is_err() { return; }
                repaint();
            });
        }
        Self { view, rx }
    }

    /// Replace the viewport, rather than enqueueing the history of scrolling.
    pub fn visible(&self, paths: Vec<String>, size: u32) {
        let (lock, cv) = &*self.view;
        let mut state = lock.lock();
        state.waiting = paths.into_iter().map(|p| (p, size)).filter(|job| !state.running.contains(job)).collect();
        if !state.waiting.is_empty() { cv.notify_all(); }
    }

    pub fn take(&self) -> Vec<ThumbResult> {
        let done: Vec<_> = self.rx.try_iter().collect();
        if !done.is_empty() {
            let mut state = self.view.0.lock();
            for (job, _) in &done { state.running.remove(job); }
        }
        done
    }
}

impl Drop for Thumbs {
    fn drop(&mut self) {
        self.view.0.lock().closed = true;
        self.view.1.notify_all();
    }
}

pub fn is_image_ext(ext: &str) -> bool {
    matches!(ext, "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "ico" | "tif" | "tiff")
}

fn load(path: &str, is_dir: bool) -> Content {
    if is_dir {
        let n = std::fs::read_dir(path).map(|r| r.count()).unwrap_or(0);
        return Content::Info(crate::i18n::trf("フォルダ（直下 {} 項目）", &[&n]));
    }
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    let md = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) => return Content::Info(crate::i18n::trf("読めません: {}", &[&e])),
    };
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "ico" | "tif" | "tiff" => {
            if md.len() > MAX_IMAGE_BYTES {
                return Content::Info(crate::i18n::trf("画像が大きすぎます（{} MB）", &[&(md.len() >> 20)]));
            }
            match image::open(path) {
                Ok(img) => {
                    // 表示用に縮小（長辺 1024）
                    let img = if img.width().max(img.height()) > 1024 { img.thumbnail(1024, 1024) } else { img };
                    let rgba = img.to_rgba8();
                    Content::Image { size: [rgba.width() as usize, rgba.height() as usize], rgba: rgba.into_raw() }
                }
                Err(e) => Content::Info(crate::i18n::trf("画像を読めません: {}", &[&e])),
            }
        }
        "txt" | "md" | "rs" | "c" | "h" | "cpp" | "hpp" | "py" | "js" | "ts" | "json" | "toml" | "yaml" | "yml" | "ini" | "cfg" | "log" | "csv" | "xml" | "html" | "htm" | "css" | "bat" | "ps1" | "sh" | "java" | "cs" | "go" | "lua" | "sql" | "tex" | "efu" => {
            match std::fs::File::open(path) {
                Ok(mut f) => {
                    use std::io::Read;
                    let mut buf = vec![0u8; TEXT_BYTES];
                    let n = f.read(&mut buf).unwrap_or(0);
                    buf.truncate(n);
                    let s = String::from_utf8_lossy(&buf).into_owned();
                    Content::Text(if md.len() as usize > n { crate::i18n::trf("{}\n…（先頭 {} KB）", &[&s, &(n >> 10)]) } else { s })
                }
                Err(e) => Content::Info(crate::i18n::trf("読めません: {}", &[&e])),
            }
        }
        _ => Content::Info(crate::i18n::trf("{} バイト（プレビュー非対応の種類）", &[&(md.len())])),
    }
}
