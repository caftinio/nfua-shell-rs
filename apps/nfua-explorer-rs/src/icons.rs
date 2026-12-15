//! 1:1 NFUA Explorer Icon & See-Through Folder Thumbnail loader.
//!
//! Resolves pre-rendered multi-size PNG icons from the Explorer icon pack
//! (`classic` / `esports` folder sets, drive icons, Quick Access icons, file-type cards,
//! padlock overlays for encrypted drives) with `nfua_common_rs::icon_loader::IconLoader`
//! fallback, bounded-memory image thumbnail decoding, and a non-blocking async
//! see-through folder preview compositor matching `widgets.py::_folder_with_pictures`.

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::io::Read;
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use nfua_common_rs::filmstrip;
use nfua_common_rs::icon_loader::{self, IconLoader, IconPixmap};
use nfua_common_rs::paths::{self, XdgKind};

use crate::fs_ops;
use crate::thumb_queue::ThumbQueue;
use crate::status_info::StatusProbe;

const PNG_SIZES: &[u32] = &[16, 20, 24, 32, 40, 48, 64, 96, 128, 192, 256];
const THUMB_DISK_CACHE_LIMIT_BYTES: u64 = 160 * 1024 * 1024;
const THUMB_DISK_CACHE_TARGET_BYTES: u64 = 128 * 1024 * 1024;

const FOLDER_ICON_NAMES: &[&str] = &[
    "folder",
    "folder_open",
    "home",
    "desktop",
    "documents",
    "downloads",
    "music",
    "pictures",
    "videos",
    "zip_folder",
    "folder_media",
];

const COVER_NAMES: &[&str] = &["cover", "folder", "poster", "front", "thumb", "albumart"];
const FOLDER_SCAN_LOCAL: usize = 2000;
const FOLDER_SCAN_NET: usize = 300;
const FOLDER_SUBDIRS: usize = 4;

type FolderCacheKey = (PathBuf, i64, u32, String);
type MediaThumbKey = (PathBuf, u32);

/// Upper bound on queued (not yet decoding) media thumbnails; the oldest requests drop first.
const THUMB_QUEUE_CAP: usize = 384;
/// Upper bound on queued see-through folder previews.
const FOLDER_QUEUE_CAP: usize = 96;
/// Decoded media thumbnails kept in memory (entry count and pixel byte budget).
const THUMB_MEM_MAX_ENTRIES: usize = 1024;
const THUMB_MEM_MAX_BYTES: usize = 96 * 1024 * 1024;
const FOLDER_MEM_MAX_ENTRIES: usize = 256;
/// A queued request survives this many paint frames without being repainted before it is
/// treated as scrolled away and dropped.
const THUMB_FRAME_GRACE: u64 = 2;
/// External decoders (ffmpeg / pdftoppm) are killed after this long so one bad file cannot
/// stall a worker forever.
const EXTERNAL_DECODER_TIMEOUT: Duration = Duration::from_secs(20);

struct FolderThumbReq {
    path: PathBuf,
    px: u32,
    folder_set: String,
    base: IconPixmap,
}

struct FolderThumbResp {
    gen_id: u64,
    key: FolderCacheKey,
    pix: Option<IconPixmap>,
}

struct MediaThumbReq {
    path: PathBuf,
    mtime: i64,
    size: u64,
    px: u32,
}

struct MediaThumbResp {
    gen_id: u64,
    key: MediaThumbKey,
    pix: Option<IconPixmap>,
}

/// Bounded in-memory pixmap cache that evicts the least recently painted entries instead of
/// wiping everything (which made visible thumbnails flicker back to generic icons).
struct PixCache<K> {
    max_entries: usize,
    max_bytes: usize,
    bytes: usize,
    map: HashMap<K, (Option<IconPixmap>, u64)>,
}

impl<K: Eq + std::hash::Hash + Clone> PixCache<K> {
    fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            max_entries: max_entries.max(1),
            max_bytes,
            bytes: 0,
            map: HashMap::new(),
        }
    }

    fn pix_bytes(p: &Option<IconPixmap>) -> usize {
        p.as_ref().map_or(0, |p| p.rgba.len())
    }

    fn get(&mut self, key: &K, frame: u64) -> Option<Option<IconPixmap>> {
        let (pix, last) = self.map.get_mut(key)?;
        *last = frame;
        Some(pix.clone())
    }

    fn insert(&mut self, key: K, pix: Option<IconPixmap>, frame: u64) {
        self.bytes += Self::pix_bytes(&pix);
        if let Some((old, _)) = self.map.insert(key, (pix, frame)) {
            self.bytes -= Self::pix_bytes(&old);
        }
        if self.map.len() > self.max_entries || self.bytes > self.max_bytes {
            self.evict_to(self.max_entries * 3 / 4, self.max_bytes / 4 * 3);
        }
    }

    fn evict_to(&mut self, entries: usize, bytes: usize) {
        let mut order: Vec<(u64, K)> = self.map.iter().map(|(k, (_, f))| (*f, k.clone())).collect();
        order.sort_by_key(|(f, _)| *f);
        for (_, k) in order {
            if self.map.len() <= entries && self.bytes <= bytes {
                break;
            }
            if let Some((old, _)) = self.map.remove(&k) {
                self.bytes -= Self::pix_bytes(&old);
            }
        }
    }

    fn clear(&mut self) {
        self.map.clear();
        self.bytes = 0;
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.map.len()
    }
}

pub struct ExplorerIcons {
    pub loader: IconLoader,
    /// Free space and picture sizes for the status bar; delivered with the thumbnails.
    pub status: StatusProbe,
    icon_dir: Option<PathBuf>,
    folder_set: String,
    cache: HashMap<(String, u32), Option<IconPixmap>>,
    /// Paint frame counter; bumped by [`ExplorerIcons::begin_thumb_frame`].
    frame: u64,
    thumb_cache: PixCache<MediaThumbKey>,
    thumb_pending: HashSet<MediaThumbKey>,
    thumb_queue: Arc<ThumbQueue<MediaThumbKey, MediaThumbReq>>,
    thumb_resp_rx: mpsc::Receiver<MediaThumbResp>,
    folder_thumb_cache: PixCache<FolderCacheKey>,
    folder_pending: HashSet<FolderCacheKey>,
    folder_queue: Arc<ThumbQueue<FolderCacheKey, FolderThumbReq>>,
    resp_rx: mpsc::Receiver<FolderThumbResp>,
}

impl Drop for ExplorerIcons {
    fn drop(&mut self) {
        self.thumb_queue.close();
        self.folder_queue.close();
    }
}

/// Run one decode on a worker thread; a panic inside a decoder yields `None` instead of
/// killing the worker (a corrupt file must never stop all later thumbnails).
fn guarded_decode<F: FnOnce() -> Option<IconPixmap>>(f: F) -> Option<IconPixmap> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or(None)
}

impl ExplorerIcons {
    pub fn new(folder_set: &str) -> Self {
        let icon_dir = discover_icon_dir();
        let set = if folder_set == "esports" {
            "esports".to_string()
        } else {
            "classic".to_string()
        };
        let folder_queue: Arc<ThumbQueue<FolderCacheKey, FolderThumbReq>> =
            Arc::new(ThumbQueue::new(FOLDER_QUEUE_CAP));
        let (resp_tx, resp_rx) = mpsc::channel::<FolderThumbResp>();
        let fq = Arc::clone(&folder_queue);
        thread::Builder::new()
            .name("nfua-folder-thumbs".into())
            .spawn(move || {
                while let Some(job) = fq.pop_blocking() {
                    let req = job.payload;
                    let pix = guarded_decode(|| build_folder_preview(&req.path, req.px, &req.folder_set, &req.base));
                    if resp_tx
                        .send(FolderThumbResp {
                            gen_id: job.gen_id,
                            key: job.key,
                            pix,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .ok();

        // 2-thread async media thumbnail pool (images, video with filmstrip edges, PDF) + disk LRU
        // cache, fed newest-first so the cells on screen right now always decode first.
        let thumb_queue: Arc<ThumbQueue<MediaThumbKey, MediaThumbReq>> = Arc::new(ThumbQueue::new(THUMB_QUEUE_CAP));
        let (thumb_resp_tx, thumb_resp_rx) = mpsc::channel::<MediaThumbResp>();
        let writes_counter = Arc::new(AtomicU64::new(0));
        for wi in 0..2 {
            let q = Arc::clone(&thumb_queue);
            let tx = thumb_resp_tx.clone();
            let wc = Arc::clone(&writes_counter);
            thread::Builder::new()
                .name(format!("nfua-media-thumb-{wi}"))
                .spawn(move || {
                    while let Some(job) = q.pop_blocking() {
                        let req = job.payload;
                        let pix = guarded_decode(|| {
                            load_or_generate_cached_thumb(&req.path, req.mtime, req.size, req.px, &wc)
                        });
                        if tx
                            .send(MediaThumbResp {
                                gen_id: job.gen_id,
                                key: job.key,
                                pix,
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                })
                .ok();
        }

        Self {
            loader: IconLoader::new(),
            status: StatusProbe::new(),
            icon_dir,
            folder_set: set,
            cache: HashMap::new(),
            frame: 1,
            thumb_cache: PixCache::new(THUMB_MEM_MAX_ENTRIES, THUMB_MEM_MAX_BYTES),
            thumb_pending: HashSet::new(),
            thumb_queue,
            thumb_resp_rx,
            folder_thumb_cache: PixCache::new(FOLDER_MEM_MAX_ENTRIES, THUMB_MEM_MAX_BYTES),
            folder_pending: HashSet::new(),
            folder_queue,
            resp_rx,
        }
    }

    /// Mark the start of a paint pass. Every thumbnail requested (or still pending and repainted)
    /// during this pass is stamped with the new frame number.
    pub fn begin_thumb_frame(&mut self) {
        self.frame += 1;
    }

    /// End of a paint pass: queued requests for cells that have not been painted for a couple
    /// of frames (scrolled far away, view switched) are dropped so they never delay what is
    /// visible now. They are re-requested automatically if they scroll back into view.
    pub fn end_thumb_frame(&mut self) {
        let min_frame = self.frame.saturating_sub(THUMB_FRAME_GRACE - 1);
        for k in self.thumb_queue.prune_before(min_frame) {
            self.thumb_pending.remove(&k);
        }
        for k in self.folder_queue.prune_before(min_frame) {
            self.folder_pending.remove(&k);
        }
    }

    pub fn set_folder_set(&mut self, set: &str) {
        let norm = if set == "esports" { "esports" } else { "classic" };
        if self.folder_set != norm {
            self.folder_set = norm.to_string();
            self.cache.clear();
            self.folder_thumb_cache.clear();
            self.folder_pending.clear();
            self.folder_queue.cancel_all();
        }
    }

    /// Drop every queued folder/media preview at once (folder change, sort, view switch,
    /// refresh). Decodes already running finish but their results are discarded.
    pub fn cancel_pending_folder_thumbs(&mut self) {
        self.folder_queue.cancel_all();
        self.folder_pending.clear();
        while self.resp_rx.try_recv().is_ok() {}
        self.thumb_queue.cancel_all();
        self.thumb_pending.clear();
        while self.thumb_resp_rx.try_recv().is_ok() {}
    }

    pub fn clear_caches(&mut self) {
        self.cache.clear();
        self.thumb_cache.clear();
        self.thumb_pending.clear();
        self.thumb_queue.cancel_all();
        self.folder_thumb_cache.clear();
        self.folder_pending.clear();
        self.folder_queue.cancel_all();
        self.loader.clear();
    }

    /// Drain completed async folder and media previews into the bounded caches.
    /// Returns `true` if any visible thumbnail finished and requires a repaint.
    pub fn poll_folder_thumbs(&mut self) -> bool {
        let cur_gen = self.folder_queue.generation();
        let mut updated = self.status.poll();
        while let Ok(resp) = self.resp_rx.try_recv() {
            if resp.gen_id != cur_gen {
                continue;
            }
            self.folder_pending.remove(&resp.key);
            let has_pic = resp.pix.is_some();
            self.folder_thumb_cache.insert(resp.key, resp.pix, self.frame);
            if has_pic {
                updated = true;
            }
        }
        let cur_tgen = self.thumb_queue.generation();
        while let Ok(resp) = self.thumb_resp_rx.try_recv() {
            if resp.gen_id != cur_tgen {
                continue;
            }
            self.thumb_pending.remove(&resp.key);
            let has_pic = resp.pix.is_some();
            self.thumb_cache.insert(resp.key, resp.pix, self.frame);
            if has_pic {
                updated = true;
            }
        }
        updated
    }

    pub fn has_pending_folder_thumbs(&self) -> bool {
        !self.folder_pending.is_empty() || !self.thumb_pending.is_empty() || self.status.is_waiting()
    }

    /// Request a see-through folder preview asynchronously (non-blocking).
    /// Returns `Some(composited_pixmap)` if ready, or `None` while loading / if folder has no media.
    pub fn load_folder_preview(&mut self, path: &Path, mtime: i64, px: u32) -> Option<IconPixmap> {
        let sz = px.clamp(32, 512);
        let key: FolderCacheKey = (path.to_path_buf(), mtime, sz, self.folder_set.clone());
        if let Some(hit) = self.folder_thumb_cache.get(&key, self.frame) {
            return hit;
        }
        if self.folder_pending.contains(&key) {
            self.folder_queue.touch(&key, self.frame);
        } else {
            let base = self
                .load("folder", sz)
                .unwrap_or_else(|| synthesize_folder_base(sz));
            self.folder_pending.insert(key.clone());
            let req = FolderThumbReq {
                path: path.to_path_buf(),
                px: sz,
                folder_set: self.folder_set.clone(),
                base,
            };
            for k in self.folder_queue.push(key, req, self.frame) {
                self.folder_pending.remove(&k);
            }
        }
        None
    }

    /// Synchronous folder preview builder (used by deterministic screenshots and unit tests).
    pub fn load_folder_preview_sync(&mut self, path: &Path, mtime: i64, px: u32) -> Option<IconPixmap> {
        let sz = px.clamp(32, 512);
        let key: FolderCacheKey = (path.to_path_buf(), mtime, sz, self.folder_set.clone());
        if let Some(hit) = self.folder_thumb_cache.get(&key, self.frame) {
            return hit;
        }
        let base = self
            .load("folder", sz)
            .unwrap_or_else(|| synthesize_folder_base(sz));
        let pix = build_folder_preview(path, sz, &self.folder_set, &base);
        self.folder_thumb_cache.insert(key, pix.clone(), self.frame);
        pix
    }

    pub fn load(&mut self, name: &str, px: u32) -> Option<IconPixmap> {
        let sz = px.clamp(12, 512);
        let key = (name.to_string(), sz);
        if let Some(cached) = self.cache.get(&key) {
            return cached.clone();
        }
        if self.cache.len() >= 512 {
            self.cache.clear();
        }
        let pix = self.load_uncached(name, sz);
        self.cache.insert(key, pix.clone());
        pix
    }

    fn load_uncached(&mut self, name: &str, sz: u32) -> Option<IconPixmap> {
        if name == "drive_locked" || name == "drive_usb_locked" {
            let base_name = if name == "drive_usb_locked" {
                "drive_usb"
            } else {
                "drive"
            };
            if let Some(mut base) = self.load_uncached(base_name, sz) {
                overlay_padlock(&mut base);
                return Some(base);
            }
        }

        let alias = match name {
            "file_image" => "qa_pictures",
            "file_video" => "qa_videos",
            "file_media" => "qa_music",
            other => other,
        };

        if let Some(ref root) = self.icon_dir {
            if let Some(p) = find_pack_icon(root, &self.folder_set, alias, sz) {
                if let Some(pix) = icon_loader::decode_icon_file(&p, sz) {
                    return Some(pix);
                }
            }
        }

        // Fallback to system XDG IconLoader
        let xdg_fallback = match alias {
            "folder" | "qa_folder" => "folder",
            "desktop" | "qa_desktop" => "user-desktop",
            "downloads" | "qa_downloads" => "folder-download",
            "documents" | "qa_documents" => "folder-documents",
            "pictures" | "qa_pictures" => "folder-pictures",
            "music" | "qa_music" => "folder-music",
            "videos" | "qa_videos" => "folder-videos",
            "this_pc" => "computer",
            "quick_access" => "emblem-favorite",
            "network" => "network-workgroup",
            "trash_empty" => "user-trash",
            "trash_full" => "user-trash-full",
            "drive" | "drive_os" => "drive-harddisk",
            "drive_usb" => "drive-removable-media-usb",
            "drive_net" | "drive_disconnected" => "network-server",
            "drive_optical" | "disc_image" => "media-optical",
            "zip_folder" | "file_7z" | "file_tar" | "file_rar" => "package-x-generic",
            "file_app" | "file_exe" => "application-x-executable",
            "file_pdf" => "application-pdf",
            "file_txt" => "text-x-generic",
            other => other,
        };
        if let Some(p) = self.loader.load(xdg_fallback, sz).cloned() {
            return Some(p);
        }
        if alias == "folder" {
            return Some(synthesize_folder_base(sz));
        }
        None
    }

    /// Non-blocking async thumbnail request for images, videos, and PDFs.
    /// Returns immediately from memory cache or schedules background worker + disk cache.
    pub fn load_thumb(&mut self, path: &Path, sz: u32) -> Option<IconPixmap> {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        if !is_thumbable_ext(&ext) {
            return None;
        }
        let px = sz.clamp(32, 512);
        let key = (path.to_path_buf(), px);
        if let Some(hit) = self.thumb_cache.get(&key, self.frame) {
            return hit;
        }
        if self.thumb_pending.contains(&key) {
            // Still on screen: keep it at the front of the queue.
            self.thumb_queue.touch(&key, self.frame);
            return None;
        }
        let Ok(meta) = fs::metadata(path) else {
            self.thumb_cache.insert(key, None, self.frame);
            return None;
        };
        if !thumb_source_size_ok(&ext, meta.len()) {
            self.thumb_cache.insert(key, None, self.frame);
            return None;
        }
        self.thumb_pending.insert(key.clone());
        let req = MediaThumbReq {
            path: path.to_path_buf(),
            mtime: meta.mtime(),
            size: meta.len(),
            px,
        };
        for k in self.thumb_queue.push(key, req, self.frame) {
            self.thumb_pending.remove(&k);
        }
        None
    }

    /// Synchronous thumbnail loader (used by Quick Look / deterministic screenshots).
    #[allow(dead_code)]
    pub fn load_thumb_sync(&mut self, path: &Path, sz: u32) -> Option<IconPixmap> {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        if !is_thumbable_ext(&ext) {
            return None;
        }
        let px = sz.clamp(32, 512);
        let key = (path.to_path_buf(), px);
        if let Some(hit) = self.thumb_cache.get(&key, self.frame) {
            return hit;
        }
        let meta = fs::metadata(path).ok()?;
        if !thumb_source_size_ok(&ext, meta.len()) {
            return None;
        }
        let counter = AtomicU64::new(1);
        let pix = guarded_decode(|| load_or_generate_cached_thumb(path, meta.mtime(), meta.len(), px, &counter));
        self.thumb_cache.insert(key, pix.clone(), self.frame);
        pix
    }

    /// Return a cached thumbnail for `path` (from memory or disk PNG cache) without spawning
    /// any external decoder process (`ffmpeg` / `pdftoppm`). Used by instant Spacebar Quick-Look.
    pub fn cached_thumb_only(&mut self, path: &Path) -> Option<IconPixmap> {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        if !is_thumbable_ext(&ext) {
            return None;
        }
        for sz in [256u32, 192, 128, 96, 64, 48] {
            let key = (path.to_path_buf(), sz);
            if let Some(Some(pix)) = self.thumb_cache.get(&key, self.frame) {
                return Some(pix);
            }
        }
        for ((p, _), (val, _)) in &self.thumb_cache.map {
            if p == path {
                if let Some(pix) = val {
                    return Some(pix.clone());
                }
            }
        }
        let meta = fs::metadata(path).ok()?;
        if !thumb_source_size_ok(&ext, meta.len()) {
            return None;
        }
        let is_video = fs_ops::is_video_ext(&ext);
        for px in [256u32, 192, 128, 96] {
            let cache_p = thumb_cache_file(path, meta.mtime(), meta.len(), px);
            if cache_p.is_file() {
                let cached = if is_video {
                    fs::read(&cache_p)
                        .ok()
                        .and_then(|b| icon_loader::decode_png_bytes_native(&b))
                } else {
                    icon_loader::decode_icon_file(&cache_p, px)
                };
                if let Some(pix) = cached {
                    self.thumb_cache
                        .insert((path.to_path_buf(), px), Some(pix.clone()), self.frame);
                    return Some(pix);
                }
            }
        }
        None
    }
}

/// Skip empty files and absurdly large non-video sources (pictures over 64 MiB, PDFs/other over 8 GiB).
/// Videos have no upper size cap because `ffmpeg` seeks the container index and decodes 1 frame with timeout.
fn thumb_source_size_ok(ext: &str, len: u64) -> bool {
    if len == 0 {
        return false;
    }
    if fs_ops::is_image_ext(ext) {
        return len <= 64 * 1024 * 1024;
    }
    if fs_ops::is_video_ext(ext) {
        return true;
    }
    len <= 8 * 1024 * 1024 * 1024
}

pub fn is_thumbable_ext(ext: &str) -> bool {
    fs_ops::is_image_ext(ext) || fs_ops::is_video_ext(ext) || ext == "pdf"
}

fn thumb_cache_dir() -> PathBuf {
    paths::xdg_base(XdgKind::Cache).join("nfua/explorer/thumbs")
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn thumb_cache_file(path: &Path, mtime: i64, size: u64, px: u32) -> PathBuf {
    // Videos are widescreen filmstrips `px` wide (`film3`); the older square crops (`v2`) are
    // never read again.
    let ext = path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).unwrap_or_default();
    let is_video = fs_ops::is_video_ext(&ext);
    let ver = if is_video { "film4_v2" } else { "v2" };
    let key_s = format!("{ver}|{}|{}|{}|{}", path.to_string_lossy(), mtime, size, px);
    let h = fnv1a64(key_s.as_bytes());
    thumb_cache_dir().join(format!("{h:016x}.png"))
}

fn save_pixmap_png_atomic(pix: &IconPixmap, dest: &Path) {
    if pix.w == 0 || pix.h == 0 || pix.rgba.len() < (pix.w as usize * pix.h as usize * 4) {
        return;
    }
    if let Some(parent) = dest.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp = dest.with_extension(format!("tmp.{}", std::process::id()));
    let Ok(f) = fs::File::create(&tmp) else {
        return;
    };
    let mut enc = png::Encoder::new(f, pix.w, pix.h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    if let Ok(mut w) = enc.write_header() {
        if w.write_image_data(&pix.rgba).is_ok() {
            let _ = fs::rename(&tmp, dest);
            return;
        }
    }
    let _ = fs::remove_file(&tmp);
}

fn prune_thumb_disk_cache_lru() {
    let dir = thumb_cache_dir();
    let Ok(rd) = fs::read_dir(&dir) else {
        return;
    };
    let mut files: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
    let mut total: u64 = 0;
    for ent in rd.flatten() {
        let p = ent.path();
        if p.extension().and_then(|s| s.to_str()) != Some("png") {
            continue;
        }
        if let Ok(meta) = ent.metadata() {
            let len = meta.len();
            let ts = meta
                .accessed()
                .or_else(|_| meta.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            total = total.saturating_add(len);
            files.push((p, len, ts));
        }
    }
    if total <= THUMB_DISK_CACHE_LIMIT_BYTES {
        return;
    }
    files.sort_by_key(|(_, _, ts)| *ts);
    for (p, len, _) in files {
        if total <= THUMB_DISK_CACHE_TARGET_BYTES {
            break;
        }
        if fs::remove_file(&p).is_ok() {
            total = total.saturating_sub(len);
        }
    }
}

fn decode_pdf_thumb(path: &Path, sz: u32) -> Option<IconPixmap> {
    let pid = std::process::id();
    let seq = fnv1a64(path.to_string_lossy().as_bytes()) & 0xffff_ffff;
    let prefix = paths::safe_tmp_dir("pdf-thumb").join(format!("nfua-pdf-thumb-{pid}-{seq}"));
    let mut cmd = Command::new("pdftoppm");
    cmd.args(["-png", "-f", "1", "-l", "1", "-singlefile", "-scale-to"])
        .arg(sz.to_string())
        .arg("--")
        .arg(path)
        .arg(&prefix);
    let ok = run_capture_with_timeout(cmd, EXTERNAL_DECODER_TIMEOUT).is_some();
    let png_path = PathBuf::from(format!("{}.png", prefix.display()));
    let res = if ok && png_path.is_file() {
        icon_loader::decode_icon_file(&png_path, sz)
    } else {
        None
    };
    let _ = fs::remove_file(&png_path);
    res
}

fn load_or_generate_cached_thumb(
    path: &Path,
    mtime: i64,
    size: u64,
    px: u32,
    writes_counter: &AtomicU64,
) -> Option<IconPixmap> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    let is_video = fs_ops::is_video_ext(&ext);
    let cache_p = thumb_cache_file(path, mtime, size, px);
    if cache_p.is_file() {
        // A filmstrip is landscape: decode it at its own size, never padded into a square.
        let cached = if is_video {
            fs::read(&cache_p).ok().and_then(|b| icon_loader::decode_png_bytes_native(&b))
        } else {
            icon_loader::decode_icon_file(&cache_p, px)
        };
        if let Some(pix) = cached {
            return Some(pix);
        }
    }
    let pix = if ext == "pdf" {
        decode_pdf_thumb(path, px)
    } else if is_video {
        decode_video_strip(path, px)
    } else {
        decode_media_thumb(path, px)
    }?;

    if !fs_ops::is_automated_session() {
        save_pixmap_png_atomic(&pix, &cache_p);
        let n = writes_counter.fetch_add(1, Ordering::Relaxed);
        if n.is_multiple_of(64) {
            prune_thumb_disk_cache_lru();
        }
    }
    Some(pix)
}

/// Scan a folder for up to `max_pics` representative media files (1:1 with `widgets.py::_folder_media_list`).
pub fn scan_folder_media_paths(dir: &Path, max_pics: usize) -> Vec<PathBuf> {
    scan_folder_media_inner(dir, max_pics, 1)
}

fn scan_folder_media_inner(dir: &Path, max_pics: usize, depth: usize) -> Vec<PathBuf> {
    let net = fs_ops::is_network_mount(dir);
    let cap = if net { FOLDER_SCAN_NET } else { FOLDER_SCAN_LOCAL };
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };

    let mut covers: Vec<PathBuf> = Vec::new();
    let mut images: Vec<(i64, String, PathBuf)> = Vec::new();
    let mut videos: Vec<(u64, PathBuf)> = Vec::new();
    let mut subdirs: Vec<PathBuf> = Vec::new();

    for ent in rd.flatten().take(cap) {
        let name = ent.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let p = ent.path();
        let Ok(ft) = ent.file_type() else {
            continue;
        };
        if ft.is_dir() {
            if depth > 0 {
                subdirs.push(p);
            }
            continue;
        }
        if !ft.is_file() {
            continue;
        }
        let ext = fs_ops::ext_of(&name);
        if fs_ops::is_image_ext(&ext) {
            let stem = name
                .rsplit_once('.')
                .map(|(s, _)| s.to_ascii_lowercase())
                .unwrap_or_default();
            if COVER_NAMES.contains(&stem.as_str()) {
                covers.push(p);
            } else {
                let mt = if net {
                    0
                } else {
                    ent.metadata().map(|m| m.mtime_nsec()).unwrap_or(0)
                };
                images.push((mt, name, p));
            }
        } else if fs_ops::is_video_ext(&ext) && !name.to_ascii_lowercase().contains("sample") {
            let sz = ent.metadata().map(|m| m.len()).unwrap_or(0);
            videos.push((sz, p));
        }
    }

    covers.sort();
    if net {
        images.sort_by(|a, b| fs_ops::natural_cmp(&a.1, &b.1).then_with(|| a.2.cmp(&b.2)));
    } else {
        images.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| fs_ops::natural_cmp(&a.1, &b.1))
                .then_with(|| a.2.cmp(&b.2))
        });
    }

    let mut out: Vec<PathBuf> = Vec::new();
    if let Some(c) = covers.into_iter().next() {
        out.push(c);
    }
    for (_, _, p) in images {
        if out.len() >= max_pics {
            break;
        }
        out.push(p);
    }
    if out.is_empty() && !videos.is_empty() {
        videos.sort_by_key(|(sz, _)| std::cmp::Reverse(*sz));
        if let Some((_, vp)) = videos.into_iter().next() {
            out.push(vp);
        }
    }
    if out.is_empty() && depth > 0 {
        subdirs.sort_by(|a, b| {
            let na = a.file_name().and_then(|s| s.to_str()).unwrap_or("");
            let nb = b.file_name().and_then(|s| s.to_str()).unwrap_or("");
            fs_ops::natural_cmp(na, nb)
        });
        for sd in subdirs.into_iter().take(FOLDER_SUBDIRS) {
            let found = scan_folder_media_inner(&sd, 1, depth - 1);
            if !found.is_empty() {
                out.extend(found);
                break;
            }
        }
    }
    out.truncate(max_pics);
    out
}

/// Build the ffmpeg video-filter string for square media thumbnails (details pane, folder
/// preview cards):
/// - Video files use aspect-fill center-crop so the frame fills the square card.
/// - Still images preserve original aspect ratio (`decrease`).
///
/// Icon views show videos as widescreen filmstrips instead (`decode_video_strip`).
pub(crate) fn ffmpeg_thumb_vf(ext: &str, sz: u32) -> String {
    if fs_ops::is_video_ext(ext) {
        format!(
            "scale={sz}:{sz}:force_original_aspect_ratio=increase,crop={sz}:{sz}:(iw-{sz})/2:(ih-{sz})/2"
        )
    } else {
        format!("scale={sz}:{sz}:force_original_aspect_ratio=decrease")
    }
}

/// Largest PNG edge decoded via the fast `png` crate path before falling back to
/// bounded `image::ImageReader` scaling.
const NATIVE_PNG_MAX_EDGE: u32 = 4096;
const MAX_RASTER_THUMB_DIM: u32 = 16384;
const MAX_RASTER_THUMB_ALLOC: u64 = 256 * 1024 * 1024;

/// Width, height and bit depth from a PNG's IHDR chunk, without decoding any pixels.
/// `None` if the file is not a well-formed PNG header.
pub(crate) fn png_header_info(head: &[u8]) -> Option<(u32, u32, u8)> {
    if head.len() < 25 || !head.starts_with(b"\x89PNG\r\n\x1a\n") || &head[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes([head[16], head[17], head[18], head[19]]);
    let h = u32::from_be_bytes([head[20], head[21], head[22], head[23]]);
    let depth = head[24];
    if w == 0 || h == 0 || !matches!(depth, 1 | 2 | 4 | 8 | 16) {
        return None;
    }
    Some((w, h, depth))
}

fn read_png_header(path: &Path) -> Option<(u32, u32, u8)> {
    let mut f = fs::File::open(path).ok()?;
    let mut head = [0u8; 33];
    f.read_exact(&mut head).ok()?;
    png_header_info(&head)
}

/// Run an external decoder with stdout captured, killing it after `timeout`.
/// Returns stdout only on a clean, successful exit.
fn run_capture_with_timeout(mut cmd: Command, timeout: Duration) -> Option<Vec<u8>> {
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = cmd.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let out = reader.join().ok()?;
    match status {
        Some(st) if st.success() && !out.is_empty() => Some(out),
        _ => None,
    }
}

/// Decode a raster image in-process via `image::ImageReader` with strict memory/dimension limits.
/// Avoids spawning `ffmpeg` for `.jpg`/`.jpeg`/`.jfif`/`.png`/`.webp`/`.gif`/`.bmp`.
fn decode_raster_thumb_in_process(path: &Path, sz: u32) -> Option<IconPixmap> {
    use image::{GenericImageView, ImageReader, Limits};
    use std::io::BufReader;

    guarded_decode(|| {
        let mut limits = Limits::default();
        limits.max_image_width = Some(MAX_RASTER_THUMB_DIM);
        limits.max_image_height = Some(MAX_RASTER_THUMB_DIM);
        limits.max_alloc = Some(MAX_RASTER_THUMB_ALLOC);

        let mut reader = ImageReader::open(path).ok()?;
        reader.limits(limits.clone());
        let dyn_img = match reader.decode() {
            Ok(img) => img,
            Err(_) => {
                let mut guessed = ImageReader::new(BufReader::new(fs::File::open(path).ok()?))
                    .with_guessed_format()
                    .ok()?;
                guessed.limits(limits);
                guessed.decode().ok()?
            }
        };
        let (w, h) = dyn_img.dimensions();
        if w == 0 || h == 0 || w > MAX_RASTER_THUMB_DIM || h > MAX_RASTER_THUMB_DIM {
            return None;
        }
        let rgba_bytes = u64::from(w).checked_mul(u64::from(h))?.checked_mul(4)?;
        if rgba_bytes > MAX_RASTER_THUMB_ALLOC {
            return None;
        }
        let scaled = if w > sz || h > sz {
            dyn_img.resize(sz, sz, image::imageops::FilterType::Triangle)
        } else {
            dyn_img
        };
        let rgba_img = scaled.into_rgba8();
        let (rw, rh) = rgba_img.dimensions();
        if rw == 0 || rh == 0 {
            return None;
        }
        Some(IconPixmap {
            w: rw,
            h: rh,
            rgba: rgba_img.into_raw(),
        })
    })
}

/// Decode an image natively in Rust (`.png`/`.svg` + in-process `image::ImageReader` for
/// `.jpg`/`.jpeg`/`.jfif`/`.webp`/`.gif`/`.bmp`/oversized `.png`) and videos via `ffmpeg`.
pub fn decode_media_thumb(path: &Path, target_px: u32) -> Option<IconPixmap> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    let sz = target_px.clamp(32, 512);
    if ext == "svg" {
        return icon_loader::decode_icon_file(path, sz);
    }
    if ext == "png" {
        // Not a PNG at all (truncated / renamed / zero-filled): fail fast, no decode work.
        let (w, h, _depth) = read_png_header(path)?;
        if w <= NATIVE_PNG_MAX_EDGE && h <= NATIVE_PNG_MAX_EDGE {
            // 16-bit and palette PNGs are expanded/stripped to RGBA8 by the shared decoder.
            return icon_loader::decode_icon_file(path, sz);
        }
        return decode_raster_thumb_in_process(path, sz);
    }
    if fs_ops::is_image_ext(&ext) {
        return decode_raster_thumb_in_process(path, sz);
    }
    let is_video = fs_ops::is_video_ext(&ext);
    let vf = ffmpeg_thumb_vf(&ext, sz);
    if is_video {
        return ffmpeg_best_video_frame(path, &vf, |b| icon_loader::decode_png_bytes(b, sz));
    }
    let png_bytes = ffmpeg_frame_png_at(path, &vf, None)?;
    icon_loader::decode_png_bytes(&png_bytes, sz)
}

/// Widescreen filmstrip preview of a video, `strip_w` px wide: the 16:9 frame between two
/// narrow sprocket bars (see `nfua_common_rs::filmstrip`).
pub fn decode_video_strip(path: &Path, strip_w: u32) -> Option<IconPixmap> {
    let g = filmstrip::geometry_for_width(strip_w);
    let frame = ffmpeg_best_video_frame(
        path,
        &filmstrip::ffmpeg_frame_vf(&g),
        icon_loader::decode_png_bytes_native,
    )?;
    Some(filmstrip::compose(&frame, &g))
}

fn frame_luma_stats(pix: &IconPixmap) -> (f32, u8) {
    let (pixels, _) = pix.rgba.as_chunks::<4>();
    let mut min_y = u8::MAX;
    let mut max_y = 0u8;
    let mut sum_y: u64 = 0;
    let mut count: u64 = 0;
    for &[r, g, b, _] in pixels.iter().step_by(4) {
        let y = ((77 * r as u32 + 150 * g as u32 + 29 * b as u32) >> 8) as u8;
        min_y = min_y.min(y);
        max_y = max_y.max(y);
        sum_y += y as u64;
        count += 1;
    }
    if count == 0 {
        return (0.0, 0);
    }
    (sum_y as f32 / count as f32, max_y.saturating_sub(min_y))
}

fn frame_is_mostly_dark_or_flat(pix: &IconPixmap) -> bool {
    let (mean_y, range_y) = frame_luma_stats(pix);
    mean_y < 14.0 || range_y < 18
}

fn ffmpeg_best_video_frame(
    path: &Path,
    vf: &str,
    decode: impl Fn(&[u8]) -> Option<IconPixmap>,
) -> Option<IconPixmap> {
    const SEEKS: &[&str] = &[
        "00:01:00",
        "00:03:00",
        "00:00:15",
        "00:00:03",
        "00:00:01",
        "00:00:00",
    ];
    let mut best: Option<((u8, u32), IconPixmap)> = None;
    for &ss in SEEKS {
        let Some(bytes) = ffmpeg_frame_png_at(path, vf, Some(ss)) else {
            continue;
        };
        let Some(pix) = decode(&bytes) else {
            continue;
        };
        if !frame_is_mostly_dark_or_flat(&pix) {
            return Some(pix);
        }
        let (mean_y, range_y) = frame_luma_stats(&pix);
        let score = (range_y, mean_y as u32);
        if best.as_ref().is_none_or(|(s, _)| score > *s) {
            best = Some((score, pix));
        }
    }
    best.map(|(_, pix)| pix)
}

/// One frame of `path` through the ffmpeg filter `vf`, as PNG bytes. Time-limited.
fn ffmpeg_frame_png_at(path: &Path, vf: &str, seek_sec: Option<&str>) -> Option<Vec<u8>> {
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-loglevel", "error", "-nostdin"]);
    if let Some(ss) = seek_sec {
        cmd.args(["-ss", ss]);
    }
    cmd.args(["-protocol_whitelist", "file", "-i"])
        .arg(path)
        .args(["-frames:v", "1", "-vf", vf, "-f", "image2pipe", "-vcodec", "png", "-"]);
    run_capture_with_timeout(cmd, EXTERNAL_DECODER_TIMEOUT)
}

fn build_folder_preview(dir: &Path, px: u32, folder_set: &str, base: &IconPixmap) -> Option<IconPixmap> {
    let media_paths = scan_folder_media_paths(dir, 3);
    if media_paths.is_empty() {
        return None;
    }
    let mut pics: Vec<IconPixmap> = Vec::new();
    for mp in media_paths {
        if let Some(p) = decode_media_thumb(&mp, px.max(128)) {
            pics.push(p);
        }
    }
    if pics.is_empty() {
        return None;
    }
    Some(compose_folder_preview(base, &pics, folder_set))
}

/// Composite up to 3 content thumbnails onto the front face of a folder icon (1:1 with
/// Python `widgets.py::_folder_with_pictures`):
/// - Expands front flap color up to `8.0u` via `SourceAtop` (preserving folder tab & corners)
/// - Stacks 1..=3 rounded (`classic`) or chamfered (`esports`) cards peeking up-and-right
/// - Bilinear aspect-fill scaling with crisp antialiased clip edges + subtle card rim border.
pub fn compose_folder_preview(base: &IconPixmap, pics: &[IconPixmap], folder_set: &str) -> IconPixmap {
    let mut out = base.clone();
    let n = pics.len().min(3);
    if n == 0 || out.w < 16 || out.h < 16 {
        return out;
    }
    let w = out.w as usize;
    let h = out.h as usize;
    let s = out.w.min(out.h) as f32;
    let u = s / 32.0;

    // 1. Sample front-panel fill color at (16u, 20u) and expand front panel upward to 8.0u (SourceAtop)
    let sx = ((16.0 * u).round() as usize).min(w - 1);
    let sy = ((20.0 * u).round() as usize).min(h - 1);
    let sidx = (sy * w + sx) * 4;
    let front_r = out.rgba[sidx];
    let front_g = out.rgba[sidx + 1];
    let front_b = out.rgba[sidx + 2];
    let front_a = out.rgba[sidx + 3];
    if front_a > 40 {
        let y0 = (8.0 * u).floor().max(0.0) as usize;
        let y1 = (11.0 * u).ceil().min(h as f32) as usize;
        for y in y0..y1 {
            for x in 0..w {
                let idx = (y * w + x) * 4;
                if out.rgba[idx + 3] > 20 {
                    out.rgba[idx] = front_r;
                    out.rgba[idx + 1] = front_g;
                    out.rgba[idx + 2] = front_b;
                }
            }
        }
    }

    // 2. Stack up to 3 cards inside the front face (back-most up & right, front-most bottom & left)
    let face_x = 3.1 * u;
    let face_y = 9.1 * u;
    let face_w = 25.8 * u;
    let face_h = 17.8 * u;
    let step = 1.1 * u;
    let card_w = (face_w - (n - 1) as f32 * step).max(4.0);
    let card_h = (face_h - (n - 1) as f32 * step).max(4.0);
    let classic = folder_set != "esports";
    let corner_r = 1.0 * u;
    let cut_c = 1.6 * u;
    let border_w = (s / 256.0).clamp(1.0, 2.2);

    for i in (0..n).rev() {
        let card_x = face_x + (i as f32) * step;
        let card_y = face_y + ((n - 1 - i) as f32) * step;
        let img = &pics[i];
        if img.w == 0 || img.h == 0 {
            continue;
        }
        // Aspect-fill (KeepAspectRatioByExpanding)
        let scale_fill = (card_w / img.w as f32).max(card_h / img.h as f32);
        let scaled_w = img.w as f32 * scale_fill;
        let scaled_h = img.h as f32 * scale_fill;
        let off_x = card_x - (scaled_w - card_w) * 0.5;
        let off_y = card_y - (scaled_h - card_h) * 0.35;

        let x0 = (card_x.floor() as i32 - 1).max(0) as usize;
        let y0 = (card_y.floor() as i32 - 1).max(0) as usize;
        let x1 = ((card_x + card_w).ceil() as i32 + 1).min(w as i32) as usize;
        let y1 = ((card_y + card_h).ceil() as i32 + 1).min(h as i32) as usize;

        for py in y0..y1 {
            for px in x0..x1 {
                let fx = px as f32 + 0.5;
                let fy = py as f32 + 0.5;
                let sdf = if classic {
                    rounded_rect_sdf(fx, fy, card_x, card_y, card_w, card_h, corner_r)
                } else {
                    chamfer_rect_sdf(fx, fy, card_x, card_y, card_w, card_h, cut_c)
                };
                if sdf > 0.75 {
                    continue;
                }
                let cov = (0.5 - sdf).clamp(0.0, 1.0);
                if cov <= 0.001 {
                    continue;
                }

                // Bilinear sample from source thumbnail
                let u_src = ((fx - off_x) / scale_fill).clamp(0.0, (img.w - 1) as f32);
                let v_src = ((fy - off_y) / scale_fill).clamp(0.0, (img.h - 1) as f32);
                let (mut sr, mut sg, mut sb, sa) = sample_bilinear(img, u_src, v_src);

                // Blend subtle dark 1-2px border around card perimeter
                let is_border = sdf > -border_w;
                if is_border {
                    let ba = 0.32_f32;
                    sr = (sr as f32 * (1.0 - ba)) as u8;
                    sg = (sg as f32 * (1.0 - ba)) as u8;
                    sb = (sb as f32 * (1.0 - ba)) as u8;
                }

                let eff_a = (sa as f32 / 255.0) * cov;
                let idx = (py * w + px) * 4;
                let dr = out.rgba[idx] as f32;
                let dg = out.rgba[idx + 1] as f32;
                let db = out.rgba[idx + 2] as f32;
                let da = out.rgba[idx + 3] as f32 / 255.0;
                let out_a = eff_a + da * (1.0 - eff_a);
                if out_a > 0.001 {
                    out.rgba[idx] = ((sr as f32 * eff_a + dr * da * (1.0 - eff_a)) / out_a)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    out.rgba[idx + 1] = ((sg as f32 * eff_a + dg * da * (1.0 - eff_a)) / out_a)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    out.rgba[idx + 2] = ((sb as f32 * eff_a + db * da * (1.0 - eff_a)) / out_a)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    out.rgba[idx + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
    }

    out
}

fn rounded_rect_sdf(px: f32, py: f32, rx: f32, ry: f32, rw: f32, rh: f32, rad: f32) -> f32 {
    let r = rad.min(rw * 0.5).min(rh * 0.5);
    let cx = rx + rw * 0.5;
    let cy = ry + rh * 0.5;
    let qx = (px - cx).abs() - (rw * 0.5 - r);
    let qy = (py - cy).abs() - (rh * 0.5 - r);
    let outside = qx.max(0.0).hypot(qy.max(0.0));
    let inside = qx.max(qy).min(0.0);
    outside + inside - r
}

fn chamfer_rect_sdf(px: f32, py: f32, rx: f32, ry: f32, rw: f32, rh: f32, cut: f32) -> f32 {
    let box_d = (rx - px)
        .max(px - (rx + rw))
        .max(ry - py)
        .max(py - (ry + rh));
    // Bottom-right diagonal cut: (x - (rx+rw)) + (y - (ry+rh)) + cut <= 0
    let diag = ((px - (rx + rw)) + (py - (ry + rh)) + cut) * std::f32::consts::FRAC_1_SQRT_2;
    box_d.max(diag)
}

fn sample_bilinear(img: &IconPixmap, u: f32, v: f32) -> (u8, u8, u8, u8) {
    let x0 = u.floor() as u32;
    let y0 = v.floor() as u32;
    let x1 = (x0 + 1).min(img.w - 1);
    let y1 = (y0 + 1).min(img.h - 1);
    let fx = u - x0 as f32;
    let fy = v - y0 as f32;
    let at = |x: u32, y: u32| -> [f32; 4] {
        let i = ((y * img.w + x) * 4) as usize;
        [
            img.rgba[i] as f32,
            img.rgba[i + 1] as f32,
            img.rgba[i + 2] as f32,
            img.rgba[i + 3] as f32,
        ]
    };
    let c00 = at(x0, y0);
    let c10 = at(x1, y0);
    let c01 = at(x0, y1);
    let c11 = at(x1, y1);
    let mut out = [0u8; 4];
    for k in 0..4 {
        let top = c00[k] * (1.0 - fx) + c10[k] * fx;
        let bot = c01[k] * (1.0 - fx) + c11[k] * fx;
        out[k] = (top * (1.0 - fy) + bot * fy).round().clamp(0.0, 255.0) as u8;
    }
    (out[0], out[1], out[2], out[3])
}

/// Synthesize a crisp classic yellow folder icon at `sz × sz` when no pack PNG is found.
pub fn synthesize_folder_base(sz: u32) -> IconPixmap {
    let s = sz.max(16);
    let mut rgba = vec![0u8; (s as usize) * (s as usize) * 4];
    let u = s as f32 / 32.0;
    for y in 0..s {
        for x in 0..s {
            let fx = x as f32 / u;
            let fy = y as f32 / u;
            let in_tab = (2.0..=13.5).contains(&fx) && (4.5..=8.5).contains(&fy);
            let in_back = (2.0..=30.0).contains(&fx) && (7.5..=28.0).contains(&fy);
            let in_front = (2.0..=30.0).contains(&fx) && (10.5..=28.0).contains(&fy);
            if !in_tab && !in_back {
                continue;
            }
            let idx = ((y * s + x) * 4) as usize;
            let (r, g, b) = if in_front {
                if fy < 11.4 {
                    (255, 224, 118)
                } else {
                    (246, 200, 74)
                }
            } else {
                (218, 165, 38)
            };
            rgba[idx] = r;
            rgba[idx + 1] = g;
            rgba[idx + 2] = b;
            rgba[idx + 3] = 255;
        }
    }
    IconPixmap { w: s, h: s, rgba }
}

fn discover_icon_dir() -> Option<PathBuf> {
    if let Ok(p) = env::var("NFUA_EXPLORER_ICONS") {
        let pb = PathBuf::from(p);
        if pb.is_dir() {
            return Some(pb);
        }
    }
    let static_candidates = [
        PathBuf::from("/usr/lib/nfua/nfua-explorer/icons"),
        PathBuf::from("/usr/share/nfua/explorer/icons"),
        paths::xdg_base(XdgKind::Data).join("nfua/explorer/icons"),
    ];
    for c in static_candidates {
        if c.is_dir() {
            return Some(c);
        }
    }
    // Check sibling `nfua-explorer/icons` relative to current executable (portable across workspaces)
    if let Ok(exe) = env::current_exe() {
        for anc in exe.ancestors().skip(1).take(6) {
            let cand = anc.join("nfua-explorer").join("icons");
            if cand.is_dir() {
                return Some(cand);
            }
        }
    }
    None
}

fn find_pack_icon(root: &Path, folder_set: &str, name: &str, target_px: u32) -> Option<PathBuf> {
    let (base, stem) = if name == "app" {
        (root.join("app"), "nfua-explorer")
    } else if FOLDER_ICON_NAMES.contains(&name) {
        (root.join("folders").join(folder_set), name)
    } else {
        (root.to_path_buf(), name)
    };
    if !base.is_dir() {
        return None;
    }

    // Exact size first, then smallest size >= target_px (downscale = crisp), then largest < target_px
    let exact = base.join(format!("{stem}_{target_px}.png"));
    if exact.is_file() {
        return Some(exact);
    }
    for &z in PNG_SIZES.iter().filter(|&&z| z > target_px) {
        let cand = base.join(format!("{stem}_{z}.png"));
        if cand.is_file() {
            return Some(cand);
        }
    }
    let svg = if name == "app" {
        base.join(format!("{stem}.svg"))
    } else {
        base.join("svg").join(format!("{stem}.svg"))
    };
    if svg.is_file() {
        return Some(svg);
    }
    for &z in PNG_SIZES.iter().rev().filter(|&&z| z < target_px) {
        let cand = base.join(format!("{stem}_{z}.png"));
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

/// Overlay a crisp gold/amber padlock badge on the bottom-right of a drive icon (R10 BitLocker/LUKS).
fn overlay_padlock(pix: &mut IconPixmap) {
    let w = pix.w as i32;
    let h = pix.h as i32;
    if w < 16 || h < 16 {
        return;
    }
    let bw = (w * 42 / 100).max(8);
    let bh = (h * 34 / 100).max(7);
    let bx = w - bw - 1;
    let by = h - bh - 1;
    let shackle_h = (bh * 65 / 100).max(4);
    let shackle_w = (bw * 62 / 100).max(4);
    let sx = bx + (bw - shackle_w) / 2;
    let sy = (by - shackle_h + 1).max(0);
    let thick = (w / 16).max(2);

    let mut set_px = |x: i32, y: i32, r: u8, g: u8, b: u8| {
        if x >= 0 && x < w && y >= 0 && y < h {
            let idx = ((y * w + x) * 4) as usize;
            if idx + 3 < pix.rgba.len() {
                pix.rgba[idx] = r;
                pix.rgba[idx + 1] = g;
                pix.rgba[idx + 2] = b;
                pix.rgba[idx + 3] = 255;
            }
        }
    };

    // Shackle arch (dark outline + silver fill)
    for y in sy..by {
        for x in sx..(sx + shackle_w) {
            let border = y < sy + thick || x < sx + thick || x >= sx + shackle_w - thick;
            if border {
                set_px(x, y, 0xe0, 0xe6, 0xed);
            }
        }
    }
    // Padlock body (amber gold #eab308 with dark border #5c3d00)
    for y in by..(by + bh) {
        for x in bx..(bx + bw) {
            let edge = x == bx || x == bx + bw - 1 || y == by || y == by + bh - 1;
            if edge {
                set_px(x, y, 0x5c, 0x3d, 0x00);
            } else {
                set_px(x, y, 0xf5, 0xb8, 0x20);
            }
        }
    }
    // Keyhole dot
    let kx = bx + bw / 2;
    let ky = by + bh / 2;
    for dy in -1..=1 {
        for dx in -1..=1 {
            if dx == 0 || dy == 0 {
                set_px(kx + dx, ky + dy, 0x3a, 0x26, 0x00);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_solid_png(path: &Path, w: u32, h: u32, r: u8, g: u8, b: u8) {
        let f = fs::File::create(path).unwrap();
        let mut enc = png::Encoder::new(f, w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().unwrap();
        let mut data = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            data.extend_from_slice(&[r, g, b, 255]);
        }
        writer.write_image_data(&data).unwrap();
    }

    fn test_dir(tag: &str) -> PathBuf {
        let dir = PathBuf::from(format!("/tmp/nfua-explorer-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn pix(w: u32) -> Option<IconPixmap> {
        Some(IconPixmap {
            w,
            h: w,
            rgba: vec![255; (w * w * 4) as usize],
        })
    }

    #[test]
    fn test_pix_cache_evicts_least_recently_painted_not_everything() {
        let mut c: PixCache<u32> = PixCache::new(8, usize::MAX);
        for k in 0..8u32 {
            c.insert(k, pix(4), u64::from(k));
        }
        // Cell 0 is still on screen and repainted in frame 100.
        assert!(c.get(&0, 100).is_some());
        c.insert(8, pix(4), 101);
        assert!(c.len() <= 6, "evicts down to 3/4 of the cap, got {}", c.len());
        assert!(c.get(&0, 102).is_some(), "recently painted thumbnail survives");
        assert!(c.get(&8, 102).is_some(), "newest thumbnail survives");
        assert!(c.get(&1, 102).is_none(), "oldest offscreen thumbnail evicted");
    }

    #[test]
    fn test_pix_cache_respects_byte_budget() {
        let one = 64 * 64 * 4;
        let mut c: PixCache<u32> = PixCache::new(1000, one * 4);
        for k in 0..10u32 {
            c.insert(k, pix(64), u64::from(k));
            assert!(c.bytes <= one * 4);
        }
        c.insert(10, None, 11);
        assert!(c.get(&10, 12).is_some());
        c.clear();
        assert_eq!(c.bytes, 0);
    }

    #[test]
    fn test_png_header_info_and_oversized_routing() {
        let dir = test_dir("pnghdr");
        let p = dir.join("wide.png");
        write_solid_png(&p, 5120, 2, 1, 2, 3);
        assert_eq!(read_png_header(&p), Some((5120, 2, 8)));
        assert!(png_header_info(b"not a png at all, just some text bytes").is_none());
        let mut bad_depth = fs::read(&p).unwrap();
        bad_depth[24] = 3;
        assert!(png_header_info(&bad_depth[..33]).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_corrupt_and_truncated_pictures_fail_gracefully() {
        let dir = test_dir("corrupt");
        let garbage = dir.join("garbage.png");
        fs::write(&garbage, b"\0\0\0 definitely not a picture").unwrap();
        assert!(decode_media_thumb(&garbage, 96).is_none());

        let good = dir.join("good.png");
        write_solid_png(&good, 300, 200, 200, 30, 30);
        let bytes = fs::read(&good).unwrap();
        let truncated = dir.join("truncated.png");
        fs::write(&truncated, &bytes[..bytes.len() / 3]).unwrap();
        assert!(decode_media_thumb(&truncated, 96).is_none());
        assert!(guarded_decode(|| panic!("decoder bug")).is_none());
        assert!(decode_media_thumb(&good, 96).is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_sixteen_bit_png_decodes_to_rgba8() {
        let dir = test_dir("png16");
        let p = dir.join("deep.png");
        let (w, h) = (320u32, 180u32);
        let f = fs::File::create(&p).unwrap();
        let mut enc = png::Encoder::new(f, w, h);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Sixteen);
        let mut wr = enc.write_header().unwrap();
        let mut data = Vec::with_capacity((w * h * 6) as usize);
        for _ in 0..(w * h) {
            data.extend_from_slice(&[0xff, 0xff, 0x80, 0x00, 0x00, 0x00]);
        }
        wr.write_image_data(&data).unwrap();
        drop(wr);
        let thumb = decode_media_thumb(&p, 96).expect("16-bit PNG thumbnail");
        assert!(thumb.w <= 96 && thumb.h <= 96);
        let c = ((thumb.h / 2 * thumb.w + thumb.w / 2) * 4) as usize;
        assert_eq!(&thumb.rgba[c..c + 4], &[255, 128, 0, 255]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_external_decoder_timeout_kills_hung_process() {
        let mut slow = Command::new("sleep");
        slow.arg("10");
        let t0 = Instant::now();
        assert!(run_capture_with_timeout(slow, Duration::from_millis(150)).is_none());
        assert!(t0.elapsed() < Duration::from_secs(5));

        let mut quick = Command::new("printf");
        quick.arg("ok");
        assert_eq!(run_capture_with_timeout(quick, Duration::from_secs(5)).as_deref(), Some(&b"ok"[..]));
        let mut failing = Command::new("false");
        failing.arg("x");
        assert!(run_capture_with_timeout(failing, Duration::from_secs(5)).is_none());
    }

    #[test]
    fn test_large_folder_scroll_prunes_offscreen_and_decodes_visible_first() {
        let dir = test_dir("bigfolder");
        let files: Vec<PathBuf> = (0..120)
            .map(|i| {
                let p = dir.join(format!("shot-{i:04}.png"));
                write_solid_png(&p, 40, 30, (i % 250) as u8, 90, 160);
                p
            })
            .collect();
        let mut icons = ExplorerIcons::new("classic");

        // Frame A: the top 100 cells are painted.
        icons.begin_thumb_frame();
        for p in &files[..100] {
            assert!(icons.load_thumb(p, 96).is_none());
        }
        icons.end_thumb_frame();

        // User drags the scrollbar to the bottom: only the last 20 cells are painted from now on.
        let visible = &files[100..];
        for _ in 0..3 {
            icons.begin_thumb_frame();
            for p in visible {
                let _ = icons.load_thumb(p, 96);
            }
            icons.end_thumb_frame();
        }
        assert!(
            icons.thumb_queue.len() <= visible.len(),
            "offscreen requests must be pruned, {} still queued",
            icons.thumb_queue.len()
        );

        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            icons.poll_folder_thumbs();
            icons.begin_thumb_frame();
            let ready = visible.iter().filter(|p| icons.load_thumb(p, 96).is_some()).count();
            icons.end_thumb_frame();
            if ready == visible.len() {
                break;
            }
            assert!(Instant::now() < deadline, "visible thumbnails never arrived ({ready}/{})", visible.len());
            thread::sleep(Duration::from_millis(10));
        }

        // Switching folders drops everything still queued from the old folder at once.
        icons.begin_thumb_frame();
        for p in &files[..60] {
            let _ = icons.load_thumb(p, 128);
        }
        icons.end_thumb_frame();
        icons.cancel_pending_folder_thumbs();
        assert_eq!(icons.thumb_queue.len(), 0);
        assert!(icons.thumb_pending.is_empty());
        drop(icons);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_seethrough_folder_preview_composites_peeking_pngs() {
        let dir = PathBuf::from(format!("/tmp/nfua-explorer-test-fthumb-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let photos = dir.join("Vacation");
        let empty = dir.join("EmptyFolder");
        fs::create_dir_all(&photos).unwrap();
        fs::create_dir_all(&empty).unwrap();

        write_solid_png(&photos.join("cover.png"), 64, 64, 24, 140, 240);
        write_solid_png(&photos.join("sunset.png"), 64, 64, 235, 75, 45);

        let found = scan_folder_media_paths(&photos, 3);
        assert_eq!(found.len(), 2);
        assert!(found[0].ends_with("cover.png"));
        assert!(scan_folder_media_paths(&empty, 3).is_empty());

        let mut icons = ExplorerIcons::new("classic");
        let comp = icons
            .load_folder_preview_sync(&photos, 1, 144)
            .expect("folder with PNGs must produce a see-through preview");
        assert_eq!(comp.w, 144);
        assert_eq!(comp.h, 144);

        // Center of front card must contain the blue cover thumbnail (high blue, low red)
        let cx = (comp.w as usize) / 2 - 4;
        let cy = (comp.h as usize) * 62 / 100;
        let idx = (cy * comp.w as usize + cx) * 4;
        assert!(
            comp.rgba[idx + 2] > 180 && comp.rgba[idx] < 80,
            "expected blue peeking cover thumbnail at ({cx},{cy}), got rgba=({},{},{},{})",
            comp.rgba[idx],
            comp.rgba[idx + 1],
            comp.rgba[idx + 2],
            comp.rgba[idx + 3]
        );

        // Empty folder returns None (uses plain folder icon)
        assert!(icons.load_folder_preview_sync(&empty, 1, 144).is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_video_thumbnail_widescreen_filmstrip_and_cache_key() {
        // 1. Video uses aspect-fill center-crop; still images preserve aspect ratio (decrease)
        assert_eq!(
            ffmpeg_thumb_vf("mp4", 96),
            "scale=96:96:force_original_aspect_ratio=increase,crop=96:96:(iw-96)/2:(ih-96)/2"
        );
        assert_eq!(
            ffmpeg_thumb_vf("mkv", 192),
            "scale=192:192:force_original_aspect_ratio=increase,crop=192:192:(iw-192)/2:(ih-192)/2"
        );
        assert_eq!(
            ffmpeg_thumb_vf("jpg", 96),
            "scale=96:96:force_original_aspect_ratio=decrease"
        );
        assert_eq!(
            ffmpeg_thumb_vf("webp", 128),
            "scale=128:128:force_original_aspect_ratio=decrease"
        );

        // 2. Versioned cache key differs from legacy v1 unversioned key and from the v2 square crop
        let sample_p = Path::new("/tmp/sample_clip.mp4");
        let v2_h = fnv1a64(format!("v2|{}|{}|{}|{}", sample_p.display(), 123, 456, 96).as_bytes());
        assert_ne!(
            thumb_cache_file(sample_p, 123, 456, 96).file_name().and_then(|s| s.to_str()),
            Some(format!("{v2_h:016x}.png").as_str()),
            "video filmstrips must not reuse square-cropped v2 cache files"
        );
        let legacy_h = fnv1a64(format!("{}|{}|{}|{}", sample_p.display(), 123, 456, 96).as_bytes());
        let v2_path = thumb_cache_file(sample_p, 123, 456, 96);
        assert_ne!(
            v2_path.file_name().and_then(|s| s.to_str()),
            Some(format!("{legacy_h:016x}.png").as_str()),
            "thumb_cache_file must use v2 version prefix to invalidate letterboxed thumbs"
        );

        // 3. End-to-end 16:9 synthetic video -> widescreen filmstrip spanning the icon cell
        let dir = PathBuf::from(format!("/tmp/nfua-explorer-test-vthumb-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let vid = dir.join("wide16x9.mp4");
        let gen = Command::new("ffmpeg")
            .args([
                "-y",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=0x2288ee:s=320x180:d=1.5",
                "-c:v",
                "mpeg4",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&vid)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if gen.map(|s| s.success()).unwrap_or(false) && vid.is_file() {
            let mut icons = ExplorerIcons::new("classic");
            // Grid cell at 200 %: Medium icons (96 px icon area) in a ~152 px wide cell.
            let strip_w = filmstrip::strip_width_for_cell(152, 96, 2.0);
            let pix = icons
                .load_thumb_sync(&vid, strip_w)
                .expect("16:9 video must decode into a widescreen filmstrip");
            let g = filmstrip::geometry_for_width(strip_w);
            assert_eq!((pix.w, pix.h), (strip_w, g.h), "full cell width, 16:9 height");
            assert!(pix.w > 96, "wider than the square icon box it used to be cramped into");
            assert!(pix.h <= 96, "fits the icon area above the label");

            let px_at = |x: u32, y: u32| -> (u8, u8, u8, u8) {
                let i = ((y * pix.w + x) * 4) as usize;
                (pix.rgba[i], pix.rgba[i + 1], pix.rgba[i + 2], pix.rgba[i + 3])
            };
            // The whole 16:9 frame is there: blue from bar to bar, top row to bottom row.
            for (x, y) in [(g.bar_w + 1, 1), (pix.w - g.bar_w - 2, 1), (pix.w / 2, pix.h / 2), (g.bar_w + 1, pix.h - 2)] {
                let p = px_at(x, y);
                assert!(p.2 > 160 && p.0 < 90 && p.3 == 255, "blue video frame expected at {x},{y}, got {p:?}");
            }
            // Narrow, crisp, opaque sprocket bars on the outer columns.
            assert_eq!(px_at(0, 0), (22, 24, 28, 255), "left filmstrip bar expected");
            assert_eq!(px_at(pix.w - 1, 0), (22, 24, 28, 255), "right filmstrip bar expected");

            // A second load comes from the disk/memory cache at the same landscape size.
            let again = icons.load_thumb_sync(&vid, strip_w).unwrap();
            assert_eq!((again.w, again.h), (pix.w, pix.h));
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_raster_thumbnails_decode_in_process_and_pdf_uses_safe_tmp() {
        let dir = test_dir("inproc-raster");
        let img = image::RgbaImage::from_pixel(160, 80, image::Rgba([20, 130, 220, 255]));
        let dyn_img = image::DynamicImage::ImageRgba8(img);

        for (fname, fmt) in [
            ("photo.jpg", image::ImageFormat::Jpeg),
            ("anim.gif", image::ImageFormat::Gif),
            ("pic.webp", image::ImageFormat::WebP),
            ("bitmap.bmp", image::ImageFormat::Bmp),
        ] {
            let p = dir.join(fname);
            dyn_img.save_with_format(&p, fmt).unwrap();
            let thumb = decode_media_thumb(&p, 96).expect(fname);
            assert!(thumb.w <= 96 && thumb.h <= 96 && thumb.w > thumb.h);
        }

        // Oversized PNG (> 4096px wide) also stays in-process without ffmpeg
        let wide_png = dir.join("wide.png");
        write_solid_png(&wide_png, 4200, 120, 40, 180, 90);
        let wide_thumb = decode_media_thumb(&wide_png, 96).expect("oversized PNG");
        assert!(wide_thumb.w <= 96 && wide_thumb.h <= 96);

        let safe_dir = paths::safe_tmp_dir("pdf-thumb");
        assert!(safe_dir.to_string_lossy().starts_with("/tmp/nfua-pdf-thumb-"));
        assert!(include_str!("icons.rs").contains("\"-protocol_whitelist\", \"file\""));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_thumb_source_size_ok() {
        const MIB_64: u64 = 64 * 1024 * 1024;
        const GIB_8: u64 = 8 * 1024 * 1024 * 1024;
        const GIB_56: u64 = 56 * 1024 * 1024 * 1024;
        const GIB_120: u64 = 120 * 1024 * 1024 * 1024;

        // 0 bytes rejected for image/video/pdf
        assert!(!thumb_source_size_ok("png", 0));
        assert!(!thumb_source_size_ok("mkv", 0));
        assert!(!thumb_source_size_ok("mp4", 0));
        assert!(!thumb_source_size_ok("pdf", 0));

        // 64 MiB image accepted, 64 MiB + 1 rejected
        assert!(thumb_source_size_ok("jpg", MIB_64));
        assert!(!thumb_source_size_ok("jpg", MIB_64 + 1));

        // Large 4K remuxes (56 GiB, 120 GiB) accepted for video
        assert!(thumb_source_size_ok("mkv", GIB_56));
        assert!(thumb_source_size_ok("mp4", GIB_120));

        // 8 GiB PDF accepted, 8 GiB + 1 rejected
        assert!(thumb_source_size_ok("pdf", GIB_8));
        assert!(!thumb_source_size_ok("pdf", GIB_8 + 1));
    }

    #[test]
    fn test_frame_is_mostly_dark_or_flat() {
        let make_solid = |r: u8, g: u8, b: u8| IconPixmap {
            w: 16,
            h: 16,
            rgba: [r, g, b, 255].repeat(256),
        };
        assert!(frame_is_mostly_dark_or_flat(&make_solid(0, 0, 0)));
        assert!(frame_is_mostly_dark_or_flat(&make_solid(8, 8, 8)));
        assert!(frame_is_mostly_dark_or_flat(&make_solid(120, 120, 120)));

        let mut contrast_rgba = Vec::with_capacity(16 * 16 * 4);
        for i in 0..(16 * 16) {
            let v = if i % 8 < 4 { 20 } else { 220 };
            contrast_rgba.extend_from_slice(&[v, v, v, 255]);
        }
        let normal = IconPixmap {
            w: 16,
            h: 16,
            rgba: contrast_rgba,
        };
        assert!(!frame_is_mostly_dark_or_flat(&normal));
    }

    #[test]
    fn test_video_thumb_cache_key_bumped() {
        let p = Path::new("/tmp/movie.mkv");
        let new_key = thumb_cache_file(p, 1700000000, 123456, 96);
        let old_h = fnv1a64(format!("film4|{}|{}|{}|{}", p.to_string_lossy(), 1700000000, 123456, 96).as_bytes());
        let old_key = thumb_cache_dir().join(format!("{old_h:016x}.png"));
        assert_ne!(new_key, old_key);
    }
}
