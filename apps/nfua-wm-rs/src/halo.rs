//! Unified GPU Halo Engine: uncomposited X11 T91 drop shadows via XRender + per-underlay
//! `Composite::AUTOMATIC` + `XDamage` + `XFixes`.
//!
//! Eliminates `GetImage(root)` readbacks, self-feedback smearing, and stale CPU backdrop caches:
//! - Pre-baked static A8 GPU shadow masks (`T91` 3-Gaussian math from `nfua-ui`), keyed on
//!   `(w, h, inset_t, inset_b, r_milli, active, scale_milli)` so pure drags never rebuild masks.
//! - Persistent depth-24 GPU strip backing pixmaps/pictures, resized in 64 px buckets (zero per-frame
//!   XID churn during drag).
//! - Lazy ref-counted `CompositeRedirectWindow(AUTOMATIC)` + `IncludeInferiors` Pictures ONLY on the
//!   desktop source and strictly lower windows `B` overlapped by an upper `shadow_bbox(A)`.
//!   Topmost dragged windows are never redirected for their own shadows; root is never redirected.
//! - Live `XDamage` (`ReportLevel::NON_EMPTY`) on leased underlays for 0-wakeup static idle and
//!   paced live updates when lower windows repaint/scroll.
//! - Instant `0.00 ms` fullscreen/game bypass via `halo_epoch`: releases all redirects, damage
//!   watches, pictures, and mapped strips before fullscreen geometry/state is granted.

use crate::client::Client;
use crate::frame::{self, Rgb, ShadowSpec};
use crate::geom::Rect;
use nfua_ui::math_ui::{t91_edge_fade_factor, t91_edge_fade_px};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::composite::{self, Redirect as CompositeRedirect};
use x11rb::protocol::damage::{self, ReportLevel};
use x11rb::protocol::render::{
    self, Color, CreatePictureAux, PictOp, PictType, Pictforminfo, Picture, Repeat,
};
use x11rb::protocol::shape::{self, SK, SO};
use x11rb::protocol::xfixes;
use x11rb::protocol::xproto::{
    AtomEnum, BackPixmap, ChangeWindowAttributesAux, ClipOrdering, ConfigureWindowAux,
    ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask, Gravity, ImageFormat,
    ImageOrder, Pixmap, Rectangle, StackMode, SubwindowMode, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;

/// 4x4 ordered Bayer matrix matching `nfua_ui::math_ui` for band-free 8-bit A8 mask quantization.
const BAYER_4X4: [u8; 16] = [
    0, 8, 2, 10,
    12, 4, 14, 6,
    3, 11, 1, 9,
    15, 7, 13, 5,
];

/// Maximum cached A8 strip mask sets before LRU eviction.
const MAX_MASK_CACHE: usize = 32;

/// Maximum bytes per `PutImage` chunk when uploading an A8 mask pixmap.
const MASK_UPLOAD_CHUNK_BYTES: usize = 256 * 1024;

/// Bucket granularity for persistent strip backing pixmaps (`0` realloc churn on drag).
const STRIP_BUCKET_PX: i32 = 64;

/// Quantize analytical T91 shadow alpha `0.0..=1.0` at mask-local `(px, py)` into an 8-bit A8
/// alpha byte with negated Bayer dithering so `XRenderComposite(OVER, black, A8, bg)` matches
/// `t91_apply_shadow_rgb` within `<= 1 LSB` and preserves exact `0` at `alpha <= 0.0005`.
#[inline]
pub fn t91_mask_u8(alpha: f32, px: i32, py: i32) -> u8 {
    if alpha <= 0.0005 {
        return 0;
    }
    let bayer = BAYER_4X4[(((py & 3) * 4 + (px & 3)) as usize) & 15] as f32;
    let dither = (7.5 - bayer) * (1.0 / 16.0) * (alpha * 4.0).min(1.0);
    (alpha * 255.0 + dither).round().clamp(0.0, 255.0) as u8
}

/// Cache key for pre-baked 4-strip A8 T91 shadow masks.
/// Deliberately excludes `(x, y)` so window drags NEVER rebuild or upload masks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MaskKey {
    pub w: i32,
    pub h: i32,
    pub inset_t: i32,
    pub inset_b: i32,
    pub r_milli: i32,
    pub g2: bool,
    pub active: bool,
    pub scale_milli: i32,
}

impl MaskKey {
    pub fn from_spec(spec: &ShadowSpec) -> Self {
        Self {
            w: spec.outer.w.max(1),
            h: spec.outer.h.max(1),
            inset_t: spec.inset_t,
            inset_b: spec.inset_b,
            r_milli: (spec.r_f * 1000.0).round() as i32,
            g2: spec.g2,
            active: spec.active,
            scale_milli: (spec.scale.max(1.0) * 1000.0).round() as i32,
        }
    }
}

/// CPU-side 8-bit A8 alpha mask buffer for one strip (with `pad8_bytes`-aligned scanline stride).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct A8MaskBuf {
    pub w: i32,
    pub h: i32,
    pub stride: usize,
    pub data: Vec<u8>,
}

/// Build the 4 pre-baked A8 strip mask buffers `[Top, Bottom, Left, Right]` using `math_ui` T91
/// 3-Gaussian shadow math and 9-slice corner + 1D-straight-span decomposition.
pub fn build_a8_strip_masks(spec: &ShadowSpec, pad8_bytes: usize) -> [A8MaskBuf; 4] {
    let local_outer = Rect::new(0, 0, spec.outer.w.max(1), spec.outer.h.max(1));
    let strips = frame::shadow_strip_geoms(local_outer, spec.pads, spec.inset_t, spec.inset_b);
    let pad = pad8_bytes.max(1);
    let fade_px = t91_edge_fade_px(spec.scale);
    let p = nfua_ui::math_ui::T91ShadowParams::for_focus(spec.active);
    let wf = local_outer.w as f32;
    let hf = local_outer.h as f32;
    let rf = spec.r_f;
    let g2 = spec.g2;
    let (pl, pr, pt, _pb) = spec.pads;
    let dy1_px = (p.dy1_lpx * spec.scale).ceil() as i32;
    let corner_ext = frame::corner_patch_side_for_f(rf, g2).max(2);
    let corner_span_x = corner_ext.max(fade_px);
    let corner_span_y = (corner_ext + dy1_px).max(fade_px);

    let alloc = |r: Rect| -> A8MaskBuf {
        let w = r.w.max(1);
        let h = r.h.max(1);
        let stride = (w as usize).div_ceil(pad) * pad;
        A8MaskBuf { w, h, stride, data: vec![0u8; stride * (h as usize)] }
    };

    let mut bufs = [
        alloc(strips[0]),
        alloc(strips[1]),
        alloc(strips[2]),
        alloc(strips[3]),
    ];

    // Strip 0 (Top): free outer edges = Top (py=0), Left (px=0), Right (px=w-1).
    {
        let (gr, buf) = (strips[0], &mut bufs[0]);
        let left_2d_end = (pl + corner_span_x).min(gr.w);
        let right_2d_start = (gr.w - pr - corner_span_x).max(left_2d_end);
        for py in 0..gr.h {
            let ly = (gr.y + py) as f32 + 0.5;
            let row = &mut buf.data[(py as usize) * buf.stride..(py as usize) * buf.stride + (gr.w as usize)];
            for (px, dst) in row[..left_2d_end as usize].iter_mut().enumerate() {
                let pxi = px as i32;
                let fade = t91_edge_fade_factor(py.min(pxi), fade_px);
                let a = frame::t91_shadow_alpha_for(
                    (gr.x + pxi) as f32 + 0.5,
                    ly,
                    wf,
                    hf,
                    rf,
                    spec.scale,
                    spec.active,
                    fade,
                    g2,
                );
                *dst = t91_mask_u8(a, pxi, py);
            }
            if py < pt {
                let fade_y = t91_edge_fade_factor(py, fade_px);
                let straight_a = frame::t91_shadow_alpha_for(
                    wf * 0.5,
                    ly,
                    wf,
                    hf,
                    rf,
                    spec.scale,
                    spec.active,
                    fade_y,
                    g2,
                );
                if straight_a > 0.0005 {
                    let pat = [
                        t91_mask_u8(straight_a, 0, py),
                        t91_mask_u8(straight_a, 1, py),
                        t91_mask_u8(straight_a, 2, py),
                        t91_mask_u8(straight_a, 3, py),
                    ];
                    for px in (left_2d_end as usize)..(right_2d_start as usize) {
                        row[px] = pat[px & 3];
                    }
                }
            }
            for (off, dst) in row[right_2d_start as usize..gr.w as usize].iter_mut().enumerate() {
                let pxi = right_2d_start + off as i32;
                let fade = t91_edge_fade_factor(py.min(gr.w - 1 - pxi), fade_px);
                let a = frame::t91_shadow_alpha_for(
                    (gr.x + pxi) as f32 + 0.5,
                    ly,
                    wf,
                    hf,
                    rf,
                    spec.scale,
                    spec.active,
                    fade,
                    g2,
                );
                *dst = t91_mask_u8(a, pxi, py);
            }
        }
    }

    // Strip 1 (Bottom): free outer edges = Bottom (h-1-py), Left (px=0), Right (px=w-1).
    {
        let (gr, buf) = (strips[1], &mut bufs[1]);
        let left_2d_end = (pl + corner_span_x).min(gr.w);
        let right_2d_start = (gr.w - pr - corner_span_x).max(left_2d_end);
        for py in 0..gr.h {
            let ly = (gr.y + py) as f32 + 0.5;
            let dist_bot = gr.h - 1 - py;
            let row = &mut buf.data[(py as usize) * buf.stride..(py as usize) * buf.stride + (gr.w as usize)];
            for (px, dst) in row[..left_2d_end as usize].iter_mut().enumerate() {
                let pxi = px as i32;
                let fade = t91_edge_fade_factor(dist_bot.min(pxi), fade_px);
                let a = frame::t91_shadow_alpha_for(
                    (gr.x + pxi) as f32 + 0.5,
                    ly,
                    wf,
                    hf,
                    rf,
                    spec.scale,
                    spec.active,
                    fade,
                    g2,
                );
                *dst = t91_mask_u8(a, pxi, py);
            }
            if py >= spec.inset_b {
                let fade_y = t91_edge_fade_factor(dist_bot, fade_px);
                let straight_a = frame::t91_shadow_alpha_for(
                    wf * 0.5,
                    ly,
                    wf,
                    hf,
                    rf,
                    spec.scale,
                    spec.active,
                    fade_y,
                    g2,
                );
                if straight_a > 0.0005 {
                    let pat = [
                        t91_mask_u8(straight_a, 0, py),
                        t91_mask_u8(straight_a, 1, py),
                        t91_mask_u8(straight_a, 2, py),
                        t91_mask_u8(straight_a, 3, py),
                    ];
                    for px in (left_2d_end as usize)..(right_2d_start as usize) {
                        row[px] = pat[px & 3];
                    }
                }
            }
            for (off, dst) in row[right_2d_start as usize..gr.w as usize].iter_mut().enumerate() {
                let pxi = right_2d_start + off as i32;
                let fade = t91_edge_fade_factor(dist_bot.min(gr.w - 1 - pxi), fade_px);
                let a = frame::t91_shadow_alpha_for(
                    (gr.x + pxi) as f32 + 0.5,
                    ly,
                    wf,
                    hf,
                    rf,
                    spec.scale,
                    spec.active,
                    fade,
                    g2,
                );
                *dst = t91_mask_u8(a, pxi, py);
            }
        }
    }

    // Strips 2 (Left) & 3 (Right): free outer edge = Left (px=0) / Right (px=w-1).
    for (idx, is_left) in [(2usize, true), (3usize, false)] {
        let (gr, buf) = (strips[idx], &mut bufs[idx]);
        let mut straight_alphas = vec![0.0f32; gr.w as usize];
        let mid_y = hf * 0.5;
        for px in 0..gr.w {
            let d_out = if is_left { px } else { gr.w - 1 - px };
            let fade = t91_edge_fade_factor(d_out, fade_px);
            straight_alphas[px as usize] = frame::t91_shadow_alpha_for(
                (gr.x + px) as f32 + 0.5,
                mid_y,
                wf,
                hf,
                rf,
                spec.scale,
                spec.active,
                fade,
                g2,
            );
        }
        let top_2d_end = (corner_span_y - spec.inset_t).clamp(0, gr.h);
        let bot_2d_start = (gr.h - (corner_span_y - spec.inset_b).max(0)).max(top_2d_end);
        for py in 0..gr.h {
            let row = &mut buf.data[(py as usize) * buf.stride..(py as usize) * buf.stride + (gr.w as usize)];
            if py < top_2d_end || py >= bot_2d_start {
                let ly = (gr.y + py) as f32 + 0.5;
                for (px, dst) in row.iter_mut().enumerate() {
                    let pxi = px as i32;
                    let d_out = if is_left { pxi } else { gr.w - 1 - pxi };
                    let fade = t91_edge_fade_factor(d_out, fade_px);
                    let a = frame::t91_shadow_alpha_for(
                        (gr.x + pxi) as f32 + 0.5,
                        ly,
                        wf,
                        hf,
                        rf,
                        spec.scale,
                        spec.active,
                        fade,
                        g2,
                    );
                    *dst = t91_mask_u8(a, pxi, py);
                }
            } else {
                for (px, dst) in row.iter_mut().enumerate() {
                    *dst = t91_mask_u8(straight_alphas[px], px as i32, py);
                }
            }
        }
    }

    bufs
}

/// GPU-side pre-baked A8 masks `[T, B, L, R]` for one `MaskKey`.
struct CachedMasks {
    pixmaps: [Pixmap; 4],
    pics: [Picture; 4],
    last_used: u64,
}

impl CachedMasks {
    fn free(&self, conn: &RustConnection) {
        for &pic in &self.pics {
            let _ = render::free_picture(conn, pic);
        }
        for &pm in &self.pixmaps {
            let _ = conn.free_pixmap(pm);
        }
    }
}

/// Persistent GPU backing Pixmap + Picture for one strip window (or scratch tile).
struct StripSurface {
    pixmap: Pixmap,
    pic: Picture,
    cap_w: i32,
    cap_h: i32,
}

impl StripSurface {
    fn create(
        conn: &RustConnection,
        root: Window,
        depth: u8,
        rgb24_format: u32,
        w: i32,
        h: i32,
    ) -> Result<Self, String> {
        let cap_w = ((w.max(1) as u32).div_ceil(STRIP_BUCKET_PX as u32) * (STRIP_BUCKET_PX as u32)) as i32;
        let cap_h = ((h.max(1) as u32).div_ceil(STRIP_BUCKET_PX as u32) * (STRIP_BUCKET_PX as u32)) as i32;
        let pixmap = conn.generate_id().map_err(|e| format!("halo pixmap id: {e}"))?;
        if let Err(e) = conn.create_pixmap(depth, pixmap, root, cap_w as u16, cap_h as u16) {
            return Err(format!("halo create_pixmap: {e}"));
        }
        let pic = match conn.generate_id() {
            Ok(id) => id,
            Err(e) => {
                let _ = conn.free_pixmap(pixmap);
                return Err(format!("halo pic id: {e}"));
            }
        };
        if let Err(e) = render::create_picture(conn, pic, pixmap, rgb24_format, &CreatePictureAux::new()) {
            let _ = conn.free_pixmap(pixmap);
            return Err(format!("halo create_picture: {e}"));
        }
        Ok(Self { pixmap, pic, cap_w, cap_h })
    }

    fn free(&self, conn: &RustConnection) {
        let _ = render::free_picture(conn, self.pic);
        let _ = conn.free_pixmap(self.pixmap);
    }
}

/// Per-window shadow strip state managed by [`HaloEngine`].
struct HaloWindow {
    strips: [Window; 4],
    shown: bool,
    spec: Option<ShadowSpec>,
    geoms: [Rect; 4],
    mask_key: Option<MaskKey>,
    backing: [Option<StripSurface>; 4],
    bg_bound: [Pixmap; 4],
    dirty: [bool; 4],
    pending_holes: [Vec<Rect>; 4],
    applied_holes: [Vec<Rect>; 4],
}

impl Default for HaloWindow {
    fn default() -> Self {
        Self {
            strips: [x11rb::NONE; 4],
            shown: false,
            spec: None,
            geoms: [Rect::default(); 4],
            mask_key: None,
            backing: [None, None, None, None],
            bg_bound: [x11rb::NONE; 4],
            dirty: [false; 4],
            pending_holes: [Vec::new(), Vec::new(), Vec::new(), Vec::new()],
            applied_holes: [Vec::new(), Vec::new(), Vec::new(), Vec::new()],
        }
    }
}

impl HaloWindow {
    fn free_backing(&mut self, conn: &RustConnection) {
        for (i, slot) in self.backing.iter_mut().enumerate() {
            if let Some(s) = slot.take() {
                if self.strips[i] != x11rb::NONE && self.bg_bound[i] != x11rb::NONE {
                    let _ = conn.change_window_attributes(
                        self.strips[i],
                        &ChangeWindowAttributesAux::new().background_pixmap(BackPixmap::NONE),
                    );
                }
                self.bg_bound[i] = x11rb::NONE;
                s.free(conn);
            }
        }
    }

    fn destroy(&mut self, conn: &RustConnection) {
        self.free_backing(conn);
        for &w in &self.strips {
            if w != x11rb::NONE {
                let _ = conn.destroy_window(w);
            }
        }
        self.strips = [x11rb::NONE; 4];
        self.shown = false;
    }
}

/// One leased `AUTOMATIC` redirect on a `WinType::Desktop` frame window.
struct DesktopClientLease {
    win: Window,
    target: Window,
    pic: Picture,
    damage: u32,
    rect: Rect,
}

impl DesktopClientLease {
    fn release(self, conn: &RustConnection) {
        let _ = damage::destroy(conn, self.damage);
        let _ = render::free_picture(conn, self.pic);
        let _ = composite::unredirect_window(conn, self.target, CompositeRedirect::AUTOMATIC);
    }
}

/// Active desktop source (one or more `WinType::Desktop` frames, or root wallpaper fallback).
enum DesktopSource {
    /// Leased `AUTOMATIC` redirects on `WinType::Desktop` frame windows (supports multi-monitor).
    Clients(Vec<DesktopClientLease>),
    /// Root wallpaper Pixmap wrapped in a Picture (`owned_pixmap` freed on release when WM-allocated).
    RootPixmap {
        owned_pixmap: Option<Pixmap>,
        pic: Picture,
        rect: Rect,
    },
}

impl DesktopSource {
    fn release(self, conn: &RustConnection) {
        match self {
            Self::Clients(list) => {
                for lease in list {
                    lease.release(conn);
                }
            }
            Self::RootPixmap { owned_pixmap, pic, .. } => {
                let _ = render::free_picture(conn, pic);
                if let Some(pm) = owned_pixmap {
                    let _ = conn.free_pixmap(pm);
                }
            }
        }
    }
}

/// Active lazy `AUTOMATIC` underlay lease for a lower window `B`.
struct UnderlayEntry {
    target: Window,
    pic: Picture,
    damage: u32,
    shape_region: Option<u32>,
    shape_dirty: bool,
    outer: Rect,
}

impl UnderlayEntry {
    fn release(self, conn: &RustConnection) {
        let _ = damage::destroy(conn, self.damage);
        if let Some(reg) = self.shape_region {
            let _ = xfixes::destroy_region(conn, reg);
        }
        let _ = render::free_picture(conn, self.pic);
        let _ = composite::unredirect_window(conn, self.target, CompositeRedirect::AUTOMATIC);
    }
}

#[derive(Debug, Clone, Copy)]
enum DamageTarget {
    Desktop(Window),
    Underlay(Window),
}

/// Subtract `cut` from every rectangle in `rects` (preserving non-empty remainders).
fn subtract_rect_from_slice(rects: &mut Vec<Rect>, cut: Rect) {
    let mut next = Vec::with_capacity(rects.len() + 3);
    for r in rects.drain(..) {
        let Some(h) = r.intersect(cut) else {
            next.push(r);
            continue;
        };
        if h.y > r.y {
            next.push(Rect::new(r.x, r.y, r.w, h.y - r.y));
        }
        if h.bottom() < r.bottom() {
            next.push(Rect::new(r.x, h.bottom(), r.w, r.bottom() - h.bottom()));
        }
        if h.x > r.x {
            next.push(Rect::new(r.x, h.y, h.x - r.x, h.h));
        }
        if h.right() < r.right() {
            next.push(Rect::new(h.right(), h.y, r.right() - h.right(), h.h));
        }
    }
    *rects = next;
}

/// Subtract all `holes` from `full`, returning the remaining visible bounding rectangles.
pub fn subtract_rects(full: Rect, holes: &[Rect]) -> Vec<Rect> {
    let mut kept = vec![full];
    for &hole in holes {
        if kept.is_empty() {
            break;
        }
        subtract_rect_from_slice(&mut kept, hole);
    }
    kept
}

/// Apply strip bounding shape when unleased bypass holes exist, or clear to full rectangle when empty.
fn apply_strip_holes(
    conn: &RustConnection,
    sw: Window,
    geom: Rect,
    pending: &[Rect],
    applied: &mut Vec<Rect>,
    force_reapply: bool,
) {
    if sw == x11rb::NONE {
        return;
    }
    if !force_reapply && pending == applied.as_slice() {
        return;
    }
    if pending.is_empty() {
        if !applied.is_empty() {
            let _ = shape::mask(conn, SO::SET, SK::BOUNDING, sw, 0, 0, x11rb::NONE);
        }
    } else {
        let full = Rect::new(0, 0, geom.w.max(1), geom.h.max(1));
        let kept = subtract_rects(full, pending);
        let xrects: Vec<Rectangle> = kept
            .into_iter()
            .map(|r| Rectangle {
                x: r.x as i16,
                y: r.y as i16,
                width: r.w.max(1) as u16,
                height: r.h.max(1) as u16,
            })
            .collect();
        let _ = shape::rectangles(conn, SO::SET, SK::BOUNDING, ClipOrdering::UNSORTED, sw, 0, 0, &xrects);
    }
    applied.clear();
    applied.extend_from_slice(pending);
}

/// Unified lower-window underlay eligibility predicate shared between `reconcile_underlays` and
/// `compose_rect_into`.
#[inline]
pub fn is_underlay_eligible(c: &Client, monitors: &[Rect]) -> bool {
    c.shown
        && c.client_mapped
        && !c.state.hidden
        && c.kind != crate::client::WinType::Desktop
        && !c.state.fullscreen
        && !c.bypass
        && !crate::wm::is_borderless_fullscreen_on(c, monitors)
}

/// Pure overlap predicate: true when `b` should be leased as a clean GPU underlay for upper
/// shadow-bearing windows. `A` (topmost) is never leased for its own shadow.
#[inline]
pub fn underlay_needed_by_any(
    b_win: Window,
    b_outer: Rect,
    b_eligible: bool,
    b_pos: usize,
    upper_halos: &[(Window, usize, Rect)],
) -> bool {
    if !b_eligible {
        return false;
    }
    upper_halos
        .iter()
        .any(|&(a_win, a_pos, a_bbox)| a_win != b_win && a_pos > b_pos && a_bbox.intersect(b_outer).is_some())
}

/// Merge an optional in-flight `extra_halo` entry into `upper_halos`, unioning bboxes if `ew`
/// already has a shadow entry so `capture_corner_backdrops` never shrinks `shadow_bbox` to `outer`.
fn merge_upper_halo(
    upper_halos: &mut Vec<(Window, usize, Rect)>,
    stacked: &[Window],
    extra_halo: Option<(Window, Rect)>,
) {
    let Some((ew, ebbox)) = extra_halo else {
        return;
    };
    let Some(epos) = stacked.iter().position(|&sw| sw == ew) else {
        return;
    };
    if let Some(slot) = upper_halos.iter_mut().find(|(w, _, _)| *w == ew) {
        slot.1 = epos;
        slot.2 = slot.2.union(ebbox);
    } else {
        upper_halos.push((ew, epos, ebbox));
    }
}

/// Borrowed WM scene snapshot passed to [`HaloEngine`] operations.
#[derive(Clone, Copy)]
pub struct HaloScene<'a> {
    pub clients: &'a HashMap<Window, Client>,
    pub stacked: &'a [Window],
    pub monitors: &'a [Rect],
    pub fallback_bg: Rgb,
}

/// Unified GPU Halo Engine for `nfua-wm`.
pub struct HaloEngine {
    enabled: bool,
    root: Window,
    check: Window,
    screen_rect: Rect,
    root_depth: u8,
    a8_format: u32,
    rgb24_format: u32,
    pad8_bytes: usize,
    atom_xrootpmap: u32,
    atom_esetroot: u32,

    black_pic: Option<Picture>,
    gc24: Option<u32>,
    gc8: Option<u32>,

    masks: HashMap<MaskKey, CachedMasks>,
    mask_tick: u64,

    windows: HashMap<Window, HaloWindow>,
    desktop: Option<DesktopSource>,
    desktop_probe_failed: bool,
    underlays: HashMap<Window, UnderlayEntry>,
    damage_map: HashMap<u32, DamageTarget>,
    pending_damage_ids: HashSet<u32>,

    strip_scratch: Option<StripSurface>,
    corner_scratch: Option<StripSurface>,

    halo_epoch: u64,
    fullscreen_suspended: bool,
    flush_due: Option<Instant>,
    last_flush_at: Option<Instant>,
    frame_period: Duration,

    /// Diagnostic counters for tests & verification (`0` `GetImage(root)` guaranteed).
    pub compose_count: u64,
    pub mask_rebuild_count: u64,
}

impl HaloEngine {
    /// Probe XRender / XComposite / XDamage / XFixes formats and initialize the GPU Halo Engine.
    pub fn probe(
        conn: &RustConnection,
        screen_idx: usize,
        root: Window,
        check: Window,
        screen_rect: Rect,
    ) -> Self {
        let setup = conn.setup();
        let scr = &setup.roots[screen_idx];
        let root_depth = scr.root_depth;
        let root_visual = scr.root_visual;
        let pad8_bytes = setup
            .pixmap_formats
            .iter()
            .find(|f| f.depth == 8)
            .map_or(4, |f| (f.scanline_pad / 8).max(1) as usize);

        let render_ok = render::query_version(conn, 0, 11)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|v| (v.major_version, v.minor_version) >= (0, 10));
        let composite_ok = composite::query_version(conn, 0, 4)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|v| (v.major_version, v.minor_version) >= (0, 2));
        let damage_ok = damage::query_version(conn, 1, 1)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some();
        let xfixes_ok = xfixes::query_version(conn, 5, 0)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|v| v.major_version >= 2);

        let mut a8_format = 0u32;
        let mut rgb24_format = 0u32;
        if render_ok {
            if let Ok(Ok(rep)) = render::query_pict_formats(conn).map(|c| c.reply()) {
                a8_format = rep
                    .formats
                    .iter()
                    .find(|f| is_a8_format(f))
                    .map_or(0, |f| f.id);
                let vis_fmt = rep
                    .screens
                    .get(screen_idx)
                    .into_iter()
                    .flat_map(|s| &s.depths)
                    .flat_map(|d| &d.visuals)
                    .find(|v| v.visual == root_visual)
                    .map(|v| v.format);
                rgb24_format = vis_fmt.unwrap_or_else(|| {
                    rep.formats
                        .iter()
                        .find(|f| {
                            f.type_ == PictType::DIRECT
                                && f.depth == root_depth
                                && f.direct.red_mask != 0
                                && f.direct.green_mask != 0
                                && f.direct.blue_mask != 0
                        })
                        .map_or(0, |f| f.id)
                });
            }
        }

        let atom_xrootpmap = conn
            .intern_atom(false, b"_XROOTPMAP_ID")
            .ok()
            .and_then(|c| c.reply().ok())
            .map_or(0, |r| r.atom);
        let atom_esetroot = conn
            .intern_atom(false, b"ESETROOT_PMAP_ID")
            .ok()
            .and_then(|c| c.reply().ok())
            .map_or(0, |r| r.atom);

        let enabled = render_ok
            && composite_ok
            && damage_ok
            && xfixes_ok
            && a8_format != 0
            && rgb24_format != 0;

        Self {
            enabled,
            root,
            check,
            screen_rect,
            root_depth,
            a8_format,
            rgb24_format,
            pad8_bytes,
            atom_xrootpmap,
            atom_esetroot,
            black_pic: None,
            gc24: None,
            gc8: None,
            masks: HashMap::new(),
            mask_tick: 0,
            windows: HashMap::new(),
            desktop: None,
            desktop_probe_failed: false,
            underlays: HashMap::new(),
            damage_map: HashMap::new(),
            pending_damage_ids: HashSet::new(),
            strip_scratch: None,
            corner_scratch: None,
            halo_epoch: 0,
            fullscreen_suspended: false,
            flush_due: None,
            last_flush_at: None,
            frame_period: Duration::from_micros(6_944),
            compose_count: 0,
            mask_rebuild_count: 0,
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn epoch(&self) -> u64 {
        self.halo_epoch
    }

    pub fn is_fullscreen_suspended(&self) -> bool {
        self.fullscreen_suspended
    }

    pub fn underlay_count(&self) -> usize {
        self.underlays.len()
    }

    pub fn damage_watch_count(&self) -> usize {
        self.damage_map.len()
    }

    pub fn has_desktop_lease(&self) -> bool {
        self.desktop.is_some()
    }

    pub fn active_redirect_count(&self) -> usize {
        let desk = match &self.desktop {
            Some(DesktopSource::Clients(list)) => list.len(),
            _ => 0,
        };
        desk + self.underlays.len()
    }

    pub fn mapped_strip_count(&self) -> usize {
        self.windows
            .values()
            .filter(|h| h.shown)
            .map(|h| h.strips.iter().filter(|&&w| w != x11rb::NONE).count())
            .sum()
    }

    pub fn set_frame_period(&mut self, period: Duration) {
        self.frame_period = period.clamp(Duration::from_millis(2), Duration::from_millis(16));
    }

    pub fn next_flush_due(&self) -> Option<Instant> {
        if self.fullscreen_suspended || !self.enabled {
            return None;
        }
        self.flush_due
    }

    pub fn screen_changed(&mut self, conn: &RustConnection, screen_rect: Rect) {
        if self.screen_rect == screen_rect {
            return;
        }
        self.screen_rect = screen_rect;
        self.desktop_probe_failed = false;
        if matches!(self.desktop, Some(DesktopSource::RootPixmap { .. })) {
            if let Some(d) = self.desktop.take() {
                d.release(conn);
            }
        }
        self.mark_all_dirty();
    }

    pub fn on_root_property(&mut self, conn: &RustConnection, atom: u32) {
        if atom == 0 || (atom != self.atom_xrootpmap && atom != self.atom_esetroot) {
            return;
        }
        if !matches!(self.desktop, Some(DesktopSource::Clients(_))) {
            if let Some(d) = self.desktop.take() {
                d.release(conn);
            }
            self.desktop_probe_failed = false;
            self.mark_all_dirty();
        }
    }

    /// Instant `0.00 ms` fullscreen/game bypass: bump `halo_epoch`, cancel pending flushes,
    /// unmap all shadow strips (`4 -> 0`), destroy all halo `Damage` watches, free all underlay
    /// `Picture`s/`Region`s, and release ALL `AUTOMATIC`/`MANUAL` halo redirects.
    pub fn set_fullscreen_suspend(
        &mut self,
        conn: &RustConnection,
        active: bool,
        clients: &mut HashMap<Window, Client>,
    ) -> bool {
        if self.fullscreen_suspended == active {
            return false;
        }
        self.halo_epoch = self.halo_epoch.wrapping_add(1);
        self.fullscreen_suspended = active;
        self.flush_due = None;
        if active {
            for (&win, hw) in &mut self.windows {
                if hw.shown {
                    for &s in hw.strips.iter().filter(|&&s| s != x11rb::NONE) {
                        let _ = conn.unmap_window(s);
                    }
                    hw.shown = false;
                }
                hw.dirty = [false; 4];
                if let Some(c) = clients.get_mut(&win) {
                    c.shadows.shown = false;
                    c.shadows.applied = None;
                }
            }
            self.release_all_leases(conn);
            if let Some(ss) = self.strip_scratch.take() {
                ss.free(conn);
            }
            if let Some(cs) = self.corner_scratch.take() {
                cs.free(conn);
            }
            let _ = conn.flush();
        } else {
            self.desktop_probe_failed = false;
            self.mark_all_dirty();
        }
        true
    }

    fn release_all_leases(&mut self, conn: &RustConnection) {
        self.pending_damage_ids.clear();
        self.damage_map.clear();
        for (_, u) in self.underlays.drain() {
            u.release(conn);
        }
        if let Some(d) = self.desktop.take() {
            d.release(conn);
        }
    }

    /// Release all GPU resources for `win` when unmanaged.
    pub fn remove_window(&mut self, conn: &RustConnection, win: Window) {
        if let Some(u) = self.underlays.remove(&win) {
            self.pending_damage_ids.remove(&u.damage);
            self.damage_map.remove(&u.damage);
            u.release(conn);
        }
        if let Some(mut hw) = self.windows.remove(&win) {
            hw.destroy(conn);
        }
        let mut removed_desktop = false;
        if let Some(DesktopSource::Clients(list)) = &mut self.desktop {
            if let Some(idx) = list.iter().position(|d| d.win == win) {
                let lease = list.swap_remove(idx);
                self.pending_damage_ids.remove(&lease.damage);
                self.damage_map.remove(&lease.damage);
                lease.release(conn);
                removed_desktop = true;
            }
            if list.is_empty() {
                self.desktop = None;
            }
        }
        if removed_desktop {
            self.desktop_probe_failed = false;
            self.mark_all_dirty();
        }
    }

    /// Hide shadow strips (`4/4 -> 0/4`) for `win` immediately and update `Client::shadows`.
    /// Returns `true` when `win` previously had mapped shadow strips (`hw.shown`).
    pub fn hide_window(
        &mut self,
        conn: &RustConnection,
        win: Window,
        clients: &mut HashMap<Window, Client>,
    ) -> bool {
        let mut was_shown = false;
        if let Some(hw) = self.windows.get_mut(&win) {
            if hw.shown {
                was_shown = true;
                for &s in hw.strips.iter().filter(|&&s| s != x11rb::NONE) {
                    let _ = conn.unmap_window(s);
                }
                hw.shown = false;
            }
            hw.dirty = [false; 4];
        }
        if let Some(c) = clients.get_mut(&win) {
            c.shadows.shown = false;
            c.shadows.applied = None;
        }
        was_shown
    }

    /// Invalidate cached bounding shape `Region` for underlay `win` when its shape/rounding changed.
    pub fn invalidate_underlay_shape(&mut self, win: Window) {
        if let Some(u) = self.underlays.get_mut(&win) {
            u.shape_dirty = true;
        }
    }

    /// Mark all upper windows' shadow strips intersecting `area` as dirty. Returns `true` if any
    /// strip was marked dirty.
    pub fn mark_overlapping_dirty(
        &mut self,
        area: Rect,
        skip_win: Option<Window>,
        stacked: &[Window],
        min_pos: Option<usize>,
    ) -> bool {
        if self.fullscreen_suspended || !self.enabled {
            return false;
        }
        let mut any = false;
        for (&win, hw) in &mut self.windows {
            if Some(win) == skip_win || !hw.shown {
                continue;
            }
            if let Some(floor_pos) = min_pos {
                let win_pos = stacked.iter().position(|&w| w == win);
                if win_pos.is_some_and(|p| p <= floor_pos) {
                    continue;
                }
            }
            for i in 0..4 {
                if hw.geoms[i].intersect(area).is_some() {
                    hw.dirty[i] = true;
                    any = true;
                }
            }
        }
        if any {
            self.arm_flush();
        }
        any
    }

    pub fn mark_all_dirty(&mut self) {
        if self.fullscreen_suspended || !self.enabled {
            return;
        }
        let mut any = false;
        for hw in self.windows.values_mut() {
            if hw.shown {
                hw.dirty = [true; 4];
                any = true;
            }
        }
        if any {
            self.arm_flush();
        }
    }

    fn arm_flush(&mut self) {
        let now = Instant::now();
        let due = match self.last_flush_at {
            Some(prev) if now.saturating_duration_since(prev) < self.frame_period => {
                prev + self.frame_period
            }
            _ => now,
        };
        self.flush_due = Some(match self.flush_due {
            Some(cur) => cur.min(due),
            None => due,
        });
    }

    /// Handle an incoming X11 `DamageNotify` event. Returns `true` if consumed by the halo engine.
    /// Defers `damage::subtract` into `flush_dirty` so XDamage coalesces to at most 1 notify per
    /// VBlank under continuous 144 Hz video/animation (`0/s` at idle).
    pub fn on_damage(
        &mut self,
        conn: &RustConnection,
        damage_id: u32,
        _drawable: Window,
        area: Rectangle,
        clients: &HashMap<Window, Client>,
        stacked: &[Window],
    ) -> bool {
        let Some(&target) = self.damage_map.get(&damage_id) else {
            return false;
        };
        if self.fullscreen_suspended || !self.enabled {
            let _ = damage::subtract(conn, damage_id, x11rb::NONE, x11rb::NONE);
            return true;
        }
        let hit_any = match target {
            DamageTarget::Desktop(d_win) => {
                let d_rect = match &self.desktop {
                    Some(DesktopSource::Clients(list)) => list
                        .iter()
                        .find(|d| d.win == d_win)
                        .map_or(self.screen_rect, |d| d.rect),
                    Some(DesktopSource::RootPixmap { rect, .. }) => *rect,
                    None => self.screen_rect,
                };
                let hit = if area.width > 0 && area.height > 0 {
                    Rect::new(
                        d_rect.x + i32::from(area.x),
                        d_rect.y + i32::from(area.y),
                        i32::from(area.width),
                        i32::from(area.height),
                    )
                } else {
                    d_rect
                };
                self.mark_overlapping_dirty(hit, None, stacked, None)
            }
            DamageTarget::Underlay(b_win) => {
                let b_pos = stacked.iter().position(|&w| w == b_win);
                let b_outer = clients
                    .get(&b_win)
                    .map(|c| c.outer)
                    .or_else(|| self.underlays.get(&b_win).map(|u| u.outer));
                if let Some(outer) = b_outer {
                    let hit = if area.width > 0 && area.height > 0 {
                        Rect::new(
                            outer.x + i32::from(area.x),
                            outer.y + i32::from(area.y),
                            i32::from(area.width),
                            i32::from(area.height),
                        )
                    } else {
                        outer
                    };
                    self.mark_overlapping_dirty(hit, Some(b_win), stacked, b_pos)
                } else {
                    false
                }
            }
        };
        if hit_any {
            self.pending_damage_ids.insert(damage_id);
        } else {
            let _ = damage::subtract(conn, damage_id, x11rb::NONE, x11rb::NONE);
        }
        true
    }

    /// Prepare (GPU-compose) all 4 strips of `win` for `spec` BEFORE acquiring `ServerGrabGuard`
    /// during an atomic move/resize (`apply_geometry`).
    pub fn prepare_window(
        &mut self,
        conn: &RustConnection,
        win: Window,
        spec: &ShadowSpec,
        scene: HaloScene<'_>,
    ) -> Result<([Rect; 4], [bool; 4]), String> {
        if !self.enabled || self.fullscreen_suspended {
            return Err("halo disabled or fullscreen suspended".into());
        }
        let geoms = frame::shadow_strip_geoms(spec.outer, spec.pads, spec.inset_t, spec.inset_b);
        let mask_key = MaskKey::from_spec(spec);

        self.ensure_shared_resources(conn)?;
        self.ensure_masks(conn, spec, mask_key)?;

        let old_spec = self.windows.get(&win).and_then(|hw| hw.spec);
        let size_or_look_changed = old_spec.is_none_or(|old| {
            old.outer.w != spec.outer.w
                || old.outer.h != spec.outer.h
                || old.pads != spec.pads
                || old.inset_t != spec.inset_t
                || old.inset_b != spec.inset_b
                || (old.r_f - spec.r_f).abs() > 0.01
                || old.g2 != spec.g2
                || old.active != spec.active
                || (old.scale - spec.scale).abs() > 0.001
        });
        let moved = old_spec.is_none_or(|old| old.outer.x != spec.outer.x || old.outer.y != spec.outer.y);
        let was_shown = self.windows.get(&win).is_some_and(|hw| hw.shown);

        {
            let hw = self.windows.entry(win).or_default();
            hw.spec = Some(*spec);
            hw.geoms = geoms;
            hw.mask_key = Some(mask_key);
            if !was_shown || moved || size_or_look_changed {
                hw.dirty = [true; 4];
            }
            for (i, g) in geoms.iter().enumerate() {
                let need_new = hw.backing[i]
                    .as_ref()
                    .is_none_or(|s| s.cap_w < g.w || s.cap_h < g.h);
                if need_new {
                    if let Some(old) = hw.backing[i].take() {
                        if hw.strips[i] != x11rb::NONE && hw.bg_bound[i] != x11rb::NONE {
                            let _ = conn.change_window_attributes(
                                hw.strips[i],
                                &ChangeWindowAttributesAux::new().background_pixmap(BackPixmap::NONE),
                            );
                        }
                        hw.bg_bound[i] = x11rb::NONE;
                        old.free(conn);
                    }
                    hw.backing[i] = Some(StripSurface::create(
                        conn,
                        self.root,
                        self.root_depth,
                        self.rgb24_format,
                        g.w,
                        g.h,
                    )?);
                    hw.dirty[i] = true;
                }
            }
        }

        // Reconcile desktop + overlapped lower window leases cleanly before composing.
        self.reconcile_underlays(
            conn,
            scene.clients,
            scene.stacked,
            scene.monitors,
            Some((win, frame::shadow_bbox(spec.outer, spec.pads))),
        );

        let dirty_flags = self.windows.get(&win).map_or([false; 4], |hw| hw.dirty);
        self.compose_dirty_strips(conn, win, scene)?;
        Ok((geoms, dirty_flags))
    }

    /// Commit `win`'s 4 strip windows inside `ServerGrabGuard` (zero allocations, zero `CreatePixmap`,
    /// zero `GetImage`!). Returns `[Window; 4]` strip IDs.
    pub fn commit_window_grabbed(
        &mut self,
        conn: &RustConnection,
        win: Window,
        grip: Window,
        geoms: &[Rect; 4],
        configure_geom: bool,
        clients: &mut HashMap<Window, Client>,
    ) -> [Window; 4] {
        let Some(hw) = self.windows.get_mut(&win) else {
            return [x11rb::NONE; 4];
        };
        let was_shown = hw.shown;
        let sibling = if grip != x11rb::NONE { grip } else { self.check };
        let mut prev_sib = sibling;
        for i in 0..4 {
            if hw.strips[i] == x11rb::NONE {
                let Ok(id) = conn.generate_id() else { continue };
                let aux = CreateWindowAux::new()
                    .override_redirect(1u32)
                    .background_pixmap(BackPixmap::NONE)
                    .bit_gravity(Gravity::NORTH_WEST)
                    .save_under(0u32)
                    .event_mask(EventMask::NO_EVENT);
                if conn
                    .create_window(
                        x11rb::COPY_DEPTH_FROM_PARENT,
                        id,
                        self.root,
                        geoms[i].x as i16,
                        geoms[i].y as i16,
                        geoms[i].w.max(1) as u16,
                        geoms[i].h.max(1) as u16,
                        0,
                        WindowClass::INPUT_OUTPUT,
                        x11rb::COPY_FROM_PARENT,
                        &aux,
                    )
                    .is_ok()
                {
                    let _ = shape::rectangles(
                        conn,
                        SO::SET,
                        SK::INPUT,
                        ClipOrdering::UNSORTED,
                        id,
                        0,
                        0,
                        &[],
                    );
                    let _ = conn.configure_window(
                        id,
                        &ConfigureWindowAux::new().sibling(prev_sib).stack_mode(StackMode::BELOW),
                    );
                    hw.strips[i] = id;
                    hw.bg_bound[i] = x11rb::NONE;
                }
            }
            let sw = hw.strips[i];
            if sw == x11rb::NONE {
                continue;
            }
            if !was_shown || configure_geom {
                let g = geoms[i];
                let aux = ConfigureWindowAux::new()
                    .x(g.x)
                    .y(g.y)
                    .width(g.w.max(1) as u32)
                    .height(g.h.max(1) as u32)
                    .sibling(prev_sib)
                    .stack_mode(StackMode::BELOW);
                let _ = conn.configure_window(sw, &aux);
            }
            if let Some(ref back) = hw.backing[i] {
                if hw.bg_bound[i] != back.pixmap {
                    let _ = conn.change_window_attributes(
                        sw,
                        &ChangeWindowAttributesAux::new().background_pixmap(back.pixmap),
                    );
                    hw.bg_bound[i] = back.pixmap;
                }
            }
            apply_strip_holes(
                conn,
                sw,
                geoms[i],
                &hw.pending_holes[i],
                &mut hw.applied_holes[i],
                !was_shown || configure_geom,
            );
            if !was_shown {
                let _ = conn.map_window(sw);
            }
            if let (Some(ref back), Some(gc)) = (&hw.backing[i], self.gc24) {
                let _ = conn.copy_area(
                    back.pixmap,
                    sw,
                    gc,
                    0,
                    0,
                    0,
                    0,
                    geoms[i].w.max(1) as u16,
                    geoms[i].h.max(1) as u16,
                );
            }
            hw.dirty[i] = false;
            prev_sib = sw;
        }
        hw.shown = true;
        let out = hw.strips;
        if let Some(c) = clients.get_mut(&win) {
            c.shadows.strips = out;
            c.shadows.shown = true;
        }
        out
    }

    /// Flush all pending dirty strips (from underlay `DamageNotify` or stack/visibility changes)
    /// when `now >= flush_due` (or unconditionally if `force` is true).
    /// Returns the list of windows whose strips were updated.
    pub fn flush_dirty_with_wins(
        &mut self,
        conn: &RustConnection,
        now: Instant,
        force: bool,
        scene: HaloScene<'_>,
    ) -> Vec<Window> {
        if !self.enabled || self.fullscreen_suspended {
            self.flush_due = None;
            return Vec::new();
        }
        if !force {
            let Some(due) = self.flush_due else {
                return Vec::new();
            };
            if due > now {
                return Vec::new();
            }
        }
        self.flush_due = None;

        // P5: Coalesced damage subtraction right before recomposing dirty strips.
        if !self.pending_damage_ids.is_empty() {
            let ids: Vec<u32> = self.pending_damage_ids.drain().collect();
            for dmg_id in ids {
                if self.damage_map.contains_key(&dmg_id) {
                    let _ = damage::subtract(conn, dmg_id, x11rb::NONE, x11rb::NONE);
                }
            }
        }

        let dirty_wins: Vec<Window> = self
            .windows
            .iter()
            .filter_map(|(&w, hw)| (hw.shown && hw.dirty.iter().any(|&d| d)).then_some(w))
            .collect();
        if dirty_wins.is_empty() {
            self.reconcile_underlays(conn, scene.clients, scene.stacked, scene.monitors, None);
            return Vec::new();
        }

        self.reconcile_underlays(conn, scene.clients, scene.stacked, scene.monitors, None);
        if self.ensure_shared_resources(conn).is_err() {
            self.flush_due = Some(now + self.frame_period);
            return Vec::new();
        }

        let mut flushed_wins = Vec::new();
        let mut any_err = false;
        for win in dirty_wins {
            if self.compose_dirty_strips(conn, win, scene).is_ok() {
                if let Some(hw) = self.windows.get_mut(&win) {
                    if hw.shown {
                        let mut win_flushed = false;
                        for i in 0..4 {
                            let sw = hw.strips[i];
                            if sw != x11rb::NONE && hw.dirty[i] {
                                let g = hw.geoms[i];
                                apply_strip_holes(
                                    conn,
                                    sw,
                                    g,
                                    &hw.pending_holes[i],
                                    &mut hw.applied_holes[i],
                                    false,
                                );
                                if let (Some(ref back), Some(gc)) = (&hw.backing[i], self.gc24) {
                                    let _ = conn.copy_area(
                                        back.pixmap,
                                        sw,
                                        gc,
                                        0,
                                        0,
                                        0,
                                        0,
                                        g.w.max(1) as u16,
                                        g.h.max(1) as u16,
                                    );
                                    win_flushed = true;
                                }
                                hw.dirty[i] = false;
                            }
                        }
                        if win_flushed {
                            flushed_wins.push(win);
                        }
                    }
                }
            } else {
                any_err = true;
            }
        }
        if any_err {
            self.flush_due = Some(now + self.frame_period);
        }
        if !flushed_wins.is_empty() {
            self.last_flush_at = Some(now);
        }
        flushed_wins
    }

    pub fn flush_dirty(
        &mut self,
        conn: &RustConnection,
        now: Instant,
        force: bool,
        scene: HaloScene<'_>,
    ) -> bool {
        !self.flush_dirty_with_wins(conn, now, force, scene).is_empty()
    }

    /// Reconcile `UnderlayPool` after stack order or visibility changed without moving a frame.
    pub fn reconcile_only(
        &mut self,
        conn: &RustConnection,
        clients: &HashMap<Window, Client>,
        stacked: &[Window],
        monitors: &[Rect],
    ) {
        if !self.enabled || self.fullscreen_suspended {
            return;
        }
        self.reconcile_underlays(conn, clients, stacked, monitors, None);
    }

    /// Render the 4 clean UNSHADOWED `patch x patch` corner backdrops for `win` on GPU (desktop +
    /// lower underlays `B` + `B`'s shadows, strictly excluding `win` itself) and read back ONLY
    /// our own off-screen `4*patch x patch` scratch Pixmap (`0` `GetImage(root)`!).
    pub fn capture_corner_backdrops(
        &mut self,
        conn: &RustConnection,
        scene: HaloScene<'_>,
        win: Window,
        outer: Rect,
        patch: i32,
    ) -> Option<[Vec<Rgb>; 4]> {
        if !self.enabled || self.fullscreen_suspended || patch <= 0 {
            return None;
        }
        self.ensure_shared_resources(conn).ok()?;
        let corners = [
            Rect::new(outer.x, outer.y, patch, patch),
            Rect::new(outer.right() - patch, outer.y, patch, patch),
            Rect::new(outer.x, outer.bottom() - patch, patch, patch),
            Rect::new(outer.right() - patch, outer.bottom() - patch, patch, patch),
        ];
        let mut union_bbox = outer;
        for r in &corners {
            let x0 = union_bbox.x.min(r.x);
            let y0 = union_bbox.y.min(r.y);
            let x1 = union_bbox.right().max(r.right());
            let y1 = union_bbox.bottom().max(r.bottom());
            union_bbox = Rect::new(x0, y0, x1 - x0, y1 - y0);
        }
        self.reconcile_underlays(
            conn,
            scene.clients,
            scene.stacked,
            scene.monitors,
            Some((win, union_bbox)),
        );

        let need_w = patch * 4;
        let need_h = patch;
        let recreate = self
            .corner_scratch
            .as_ref()
            .is_none_or(|s| s.cap_w < need_w || s.cap_h < need_h);
        if recreate {
            if let Some(old) = self.corner_scratch.take() {
                old.free(conn);
            }
            self.corner_scratch = StripSurface::create(
                conn,
                self.root,
                self.root_depth,
                self.rgb24_format,
                need_w,
                need_h,
            )
            .ok();
        }
        let win_pos = scene.stacked.iter().position(|&w| w == win);
        if let Some(limit) = win_pos {
            self.ensure_lower_masks(conn, scene.stacked, limit);
        }
        let scratch = self.corner_scratch.as_ref()?;
        let dst_pic = scratch.pic;
        let dst_pm = scratch.pixmap;

        for (ci, &c_rect) in corners.iter().enumerate() {
            let tile_x = (ci as i32) * patch;
            self.compose_rect_into(conn, dst_pic, (tile_x, 0), c_rect, (win, win_pos), scene);
        }

        let rep = conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                dst_pm,
                0,
                0,
                need_w as u16,
                need_h as u16,
                !0u32,
            )
            .ok()?
            .reply()
            .ok()?;
        let msb_first = conn.setup().image_byte_order == ImageOrder::MSB_FIRST;
        let row_stride = (need_w as usize) * 4;
        if rep.data.len() < row_stride * (need_h as usize) {
            return None;
        }
        let side = patch as usize;
        Some(std::array::from_fn(|ci| {
            let mut v = Vec::with_capacity(side * side);
            let x_off = ci * side;
            for py in 0..side {
                let row = &rep.data[py * row_stride..(py + 1) * row_stride];
                for px in 0..side {
                    let o = (x_off + px) * 4;
                    let rgb = if msb_first {
                        (row[o + 1], row[o + 2], row[o + 3])
                    } else {
                        (row[o + 2], row[o + 1], row[o])
                    };
                    v.push(rgb);
                }
            }
            v
        }))
    }

    /// Release all GPU resources on WM shutdown.
    pub fn shutdown(&mut self, conn: &RustConnection) {
        self.flush_due = None;
        self.release_all_leases(conn);
        for (_, mut hw) in self.windows.drain() {
            hw.destroy(conn);
        }
        for (_, m) in self.masks.drain() {
            m.free(conn);
        }
        if let Some(ss) = self.strip_scratch.take() {
            ss.free(conn);
        }
        if let Some(cs) = self.corner_scratch.take() {
            cs.free(conn);
        }
        if let Some(pic) = self.black_pic.take() {
            let _ = render::free_picture(conn, pic);
        }
        if let Some(gc) = self.gc24.take() {
            let _ = conn.free_gc(gc);
        }
        if let Some(gc) = self.gc8.take() {
            let _ = conn.free_gc(gc);
        }
    }

    // -----------------------------------------------------------------------------------------
    // Internals
    // -----------------------------------------------------------------------------------------

    fn ensure_shared_resources(&mut self, conn: &RustConnection) -> Result<(), String> {
        if self.black_pic.is_none() {
            let pic = conn.generate_id().map_err(|e| format!("halo black pic id: {e}"))?;
            render::create_solid_fill(
                conn,
                pic,
                Color { red: 0, green: 0, blue: 0, alpha: 65535 },
            )
            .map_err(|e| format!("halo solid fill: {e}"))?;
            self.black_pic = Some(pic);
        }
        if self.gc24.is_none() {
            let gc = conn.generate_id().map_err(|e| format!("halo gc24 id: {e}"))?;
            conn.create_gc(gc, self.root, &CreateGCAux::new().graphics_exposures(0))
                .map_err(|e| format!("halo create gc24: {e}"))?;
            self.gc24 = Some(gc);
        }
        Ok(())
    }

    fn ensure_masks(
        &mut self,
        conn: &RustConnection,
        spec: &ShadowSpec,
        key: MaskKey,
    ) -> Result<(), String> {
        self.mask_tick = self.mask_tick.wrapping_add(1);
        let tick = self.mask_tick;
        if let Some(entry) = self.masks.get_mut(&key) {
            entry.last_used = tick;
            return Ok(());
        }
        if self.masks.len() >= MAX_MASK_CACHE {
            let pinned: HashSet<MaskKey> = self
                .windows
                .values()
                .filter_map(|hw| hw.mask_key)
                .collect();
            while self.masks.len() >= MAX_MASK_CACHE {
                let Some(oldest_key) = self
                    .masks
                    .iter()
                    .filter(|(k, _)| !pinned.contains(k))
                    .min_by_key(|(_, v)| v.last_used)
                    .map(|(&k, _)| k)
                else {
                    break;
                };
                if let Some(old) = self.masks.remove(&oldest_key) {
                    old.free(conn);
                }
            }
        }

        let bufs = build_a8_strip_masks(spec, self.pad8_bytes);
        let mut pixmaps = [x11rb::NONE; 4];
        let mut pics = [x11rb::NONE; 4];
        let build = (|| -> Result<(), String> {
            for (i, buf) in bufs.iter().enumerate() {
                let pm = conn.generate_id().map_err(|e| format!("a8 pm id: {e}"))?;
                conn.create_pixmap(8, pm, self.root, buf.w as u16, buf.h as u16)
                    .map_err(|e| format!("a8 create_pixmap: {e}"))?;
                pixmaps[i] = pm;

                let gc8 = if let Some(gc) = self.gc8 {
                    gc
                } else {
                    let gc = conn.generate_id().map_err(|e| format!("gc8 id: {e}"))?;
                    conn.create_gc(gc, pm, &CreateGCAux::new().graphics_exposures(0))
                        .map_err(|e| format!("create gc8: {e}"))?;
                    self.gc8 = Some(gc);
                    gc
                };

                let chunk_rows = (MASK_UPLOAD_CHUNK_BYTES / buf.stride.max(1)).clamp(1, buf.h as usize);
                let mut y0 = 0usize;
                let total_h = buf.h as usize;
                while y0 < total_h {
                    let rows = chunk_rows.min(total_h - y0);
                    let start = y0 * buf.stride;
                    let end = (y0 + rows) * buf.stride;
                    conn.put_image(
                        ImageFormat::Z_PIXMAP,
                        pm,
                        gc8,
                        buf.w as u16,
                        rows as u16,
                        0,
                        y0 as i16,
                        0,
                        8,
                        &buf.data[start..end],
                    )
                    .map_err(|e| format!("a8 put_image: {e}"))?;
                    y0 += rows;
                }

                let pic = conn.generate_id().map_err(|e| format!("a8 pic id: {e}"))?;
                render::create_picture(conn, pic, pm, self.a8_format, &CreatePictureAux::new())
                    .map_err(|e| format!("a8 create_picture: {e}"))?;
                pics[i] = pic;
            }
            Ok(())
        })();

        if let Err(e) = build {
            for &pic in pics.iter().filter(|&&p| p != x11rb::NONE) {
                let _ = render::free_picture(conn, pic);
            }
            for &pm in pixmaps.iter().filter(|&&p| p != x11rb::NONE) {
                let _ = conn.free_pixmap(pm);
            }
            return Err(e);
        }

        self.mask_rebuild_count += 1;
        self.masks.insert(key, CachedMasks { pixmaps, pics, last_used: tick });
        Ok(())
    }

    fn reconcile_underlays(
        &mut self,
        conn: &RustConnection,
        clients: &HashMap<Window, Client>,
        stacked: &[Window],
        monitors: &[Rect],
        extra_halo: Option<(Window, Rect)>,
    ) {
        let mut upper_halos: Vec<(Window, usize, Rect)> = self
            .windows
            .iter()
            .filter_map(|(&w, hw)| {
                if !hw.shown {
                    return None;
                }
                let spec = hw.spec?;
                let pos = stacked.iter().position(|&sw| sw == w)?;
                Some((w, pos, frame::shadow_bbox(spec.outer, spec.pads)))
            })
            .collect();
        merge_upper_halo(&mut upper_halos, stacked, extra_halo);

        // Classic mode / empty desktop: with zero active halos (and no corner capture in flight),
        // release any active Composite redirects (underlays & DesktopSource::Clients) and skip
        // creating new desktop sources or root probes (keeping any already-cached RootPixmap,
        // which holds 0 redirects and 0 damage watches).
        if upper_halos.is_empty() && extra_halo.is_none() {
            for (_, u) in self.underlays.drain() {
                self.pending_damage_ids.remove(&u.damage);
                self.damage_map.remove(&u.damage);
                u.release(conn);
            }
            if matches!(self.desktop, Some(DesktopSource::Clients(_))) {
                if let Some(DesktopSource::Clients(list)) = self.desktop.take() {
                    for lease in list {
                        self.pending_damage_ids.remove(&lease.damage);
                        self.damage_map.remove(&lease.damage);
                        lease.release(conn);
                    }
                }
            }
            return;
        }

        self.ensure_desktop_source(conn, clients);

        let mut needed: HashSet<Window> = HashSet::new();
        for (b_pos, &b_win) in stacked.iter().enumerate() {
            let Some(c) = clients.get(&b_win) else { continue };
            let b_eligible = is_underlay_eligible(c, monitors);
            if underlay_needed_by_any(b_win, c.outer, b_eligible, b_pos, &upper_halos) {
                needed.insert(b_win);
            }
        }

        let stale: Vec<Window> = self
            .underlays
            .keys()
            .copied()
            .filter(|w| !needed.contains(w))
            .collect();
        for w in stale {
            if let Some(u) = self.underlays.remove(&w) {
                self.pending_damage_ids.remove(&u.damage);
                self.damage_map.remove(&u.damage);
                u.release(conn);
            }
        }

        for b_win in needed {
            let Some(c) = clients.get(&b_win) else { continue };
            let wants_shape = c.shaped || c.rounding.applied.is_some();
            if let Some(u) = self.underlays.get_mut(&b_win) {
                if u.outer.w != c.outer.w || u.outer.h != c.outer.h {
                    u.shape_dirty = true;
                }
                u.outer = c.outer;
                if wants_shape && (u.shape_dirty || u.shape_region.is_none()) {
                    if let Some(old_reg) = u.shape_region.take() {
                        let _ = xfixes::destroy_region(conn, old_reg);
                    }
                    if let Ok(reg) = conn.generate_id() {
                        if xfixes::create_region_from_window(conn, reg, u.target, SK::BOUNDING).is_ok() {
                            u.shape_region = Some(reg);
                        }
                    }
                    u.shape_dirty = false;
                } else if !wants_shape {
                    if let Some(old_reg) = u.shape_region.take() {
                        let _ = xfixes::destroy_region(conn, old_reg);
                    }
                    u.shape_dirty = false;
                }
                continue;
            }

            let target = c.frame;
            if composite::redirect_window(conn, target, CompositeRedirect::AUTOMATIC).is_err() {
                continue;
            }
            let Ok(pic) = conn.generate_id() else {
                let _ = composite::unredirect_window(conn, target, CompositeRedirect::AUTOMATIC);
                continue;
            };
            if render::create_picture(
                conn,
                pic,
                target,
                self.rgb24_format,
                &CreatePictureAux::new().subwindowmode(SubwindowMode::INCLUDE_INFERIORS),
            )
            .is_err()
            {
                let _ = composite::unredirect_window(conn, target, CompositeRedirect::AUTOMATIC);
                continue;
            }
            let Ok(dmg) = conn.generate_id() else {
                let _ = render::free_picture(conn, pic);
                let _ = composite::unredirect_window(conn, target, CompositeRedirect::AUTOMATIC);
                continue;
            };
            if damage::create(conn, dmg, target, ReportLevel::NON_EMPTY).is_err() {
                let _ = render::free_picture(conn, pic);
                let _ = composite::unredirect_window(conn, target, CompositeRedirect::AUTOMATIC);
                continue;
            }
            let shape_region = if wants_shape {
                conn.generate_id().ok().filter(|&reg| {
                    xfixes::create_region_from_window(conn, reg, target, SK::BOUNDING).is_ok()
                })
            } else {
                None
            };
            self.damage_map.insert(dmg, DamageTarget::Underlay(b_win));
            // P1: Trigger a clean repaint of any previously-occluded region into B's backing pixmap.
            let _ = conn.clear_area(true, c.win, 0, 0, 0, 0);
            if c.extents != crate::geom::Extents::NONE {
                let _ = conn.clear_area(false, c.frame, 0, 0, 0, 0);
                if c.title != x11rb::NONE {
                    let _ = conn.clear_area(true, c.title, 0, 0, 0, 0);
                }
            }
            self.underlays.insert(
                b_win,
                UnderlayEntry {
                    target,
                    pic,
                    damage: dmg,
                    shape_region,
                    shape_dirty: false,
                    outer: c.outer,
                },
            );
        }
    }

    fn ensure_desktop_source(&mut self, conn: &RustConnection, clients: &HashMap<Window, Client>) {
        let mut desktop_clients: Vec<(Window, Window, Rect)> = clients
            .values()
            .filter(|c| {
                c.shown
                    && c.client_mapped
                    && c.kind == crate::client::WinType::Desktop
                    && !c.bypass
            })
            .map(|c| (c.win, c.frame, c.outer))
            .collect();
        desktop_clients.sort_by_key(|&(w, _, _)| w);

        if !desktop_clients.is_empty() {
            let mut leases = match self.desktop.take() {
                Some(DesktopSource::Clients(list)) => list,
                Some(old) => {
                    old.release(conn);
                    Vec::new()
                }
                None => Vec::new(),
            };
            // Release any desktop leases that are no longer mapped/eligible or changed frame XID.
            let mut kept = Vec::with_capacity(desktop_clients.len());
            for lease in leases.drain(..) {
                if let Some(&(_, _, rect)) = desktop_clients
                    .iter()
                    .find(|&&(w, target, _)| w == lease.win && target == lease.target)
                {
                    let mut updated = lease;
                    updated.rect = rect;
                    kept.push(updated);
                } else {
                    self.pending_damage_ids.remove(&lease.damage);
                    self.damage_map.remove(&lease.damage);
                    lease.release(conn);
                }
            }
            for (d_win, target, rect) in desktop_clients {
                if kept.iter().any(|l| l.win == d_win) {
                    continue;
                }
                if composite::redirect_window(conn, target, CompositeRedirect::AUTOMATIC).is_err() {
                    continue;
                }
                let Ok(pic) = conn.generate_id() else {
                    let _ = composite::unredirect_window(conn, target, CompositeRedirect::AUTOMATIC);
                    continue;
                };
                if render::create_picture(
                    conn,
                    pic,
                    target,
                    self.rgb24_format,
                    &CreatePictureAux::new().subwindowmode(SubwindowMode::INCLUDE_INFERIORS),
                )
                .is_err()
                {
                    let _ = composite::unredirect_window(conn, target, CompositeRedirect::AUTOMATIC);
                    continue;
                }
                let Ok(dmg) = conn.generate_id() else {
                    let _ = render::free_picture(conn, pic);
                    let _ = composite::unredirect_window(conn, target, CompositeRedirect::AUTOMATIC);
                    continue;
                };
                if damage::create(conn, dmg, target, ReportLevel::NON_EMPTY).is_err() {
                    let _ = render::free_picture(conn, pic);
                    let _ = composite::unredirect_window(conn, target, CompositeRedirect::AUTOMATIC);
                    continue;
                }
                self.damage_map.insert(dmg, DamageTarget::Desktop(d_win));
                kept.push(DesktopClientLease {
                    win: d_win,
                    target,
                    pic,
                    damage: dmg,
                    rect,
                });
            }
            if !kept.is_empty() {
                self.desktop = Some(DesktopSource::Clients(kept));
                return;
            }
        }

        // No WinType::Desktop clients mapped: if we were holding Client desktop leases, release them.
        if matches!(self.desktop, Some(DesktopSource::Clients(_))) {
            if let Some(DesktopSource::Clients(list)) = self.desktop.take() {
                for lease in list {
                    self.pending_damage_ids.remove(&lease.damage);
                    self.damage_map.remove(&lease.damage);
                    lease.release(conn);
                }
            }
            self.desktop_probe_failed = false;
        }

        if self.desktop.is_some() || self.desktop_probe_failed {
            return;
        }

        // Fallback 1: validated root wallpaper Pixmap property (_XROOTPMAP_ID / ESETROOT_PMAP_ID).
        // P3: Never snapshot root with windows on it; fall back cleanly to solid theme background.
        for atom in [self.atom_xrootpmap, self.atom_esetroot] {
            if atom == 0 {
                continue;
            }
            if let Ok(ck) = conn.get_property(false, self.root, atom, AtomEnum::PIXMAP, 0, 1) {
                if let Ok(rep) = ck.reply() {
                    if let Some(pm) = rep.value32().and_then(|mut it| it.next()).filter(|&p| p != 0) {
                        if let Ok(Ok(g)) = conn.get_geometry(pm).map(|c| c.reply()) {
                            if g.depth == self.root_depth && g.width > 0 && g.height > 0 {
                                if let Ok(pic) = conn.generate_id() {
                                    if render::create_picture(
                                        conn,
                                        pic,
                                        pm,
                                        self.rgb24_format,
                                        &CreatePictureAux::new().repeat(Repeat::NORMAL),
                                    )
                                    .ok()
                                    .and_then(|c| c.check().ok())
                                    .is_some()
                                    {
                                        self.desktop = Some(DesktopSource::RootPixmap {
                                            owned_pixmap: None,
                                            pic,
                                            rect: self.screen_rect,
                                        });
                                        return;
                                    }
                                    let _ = render::free_picture(conn, pic);
                                }
                            }
                        }
                    }
                }
            }
        }

        self.desktop_probe_failed = true;
    }

    fn ensure_lower_masks(&mut self, conn: &RustConnection, stacked: &[Window], limit: usize) {
        let missing: Vec<(MaskKey, ShadowSpec)> = stacked[..limit]
            .iter()
            .filter_map(|&b_win| {
                let bhw = self.windows.get(&b_win).filter(|h| h.shown)?;
                let k = bhw.mask_key?;
                if self.masks.contains_key(&k) {
                    return None;
                }
                Some((k, bhw.spec?))
            })
            .collect();
        for (k, spec) in missing {
            let _ = self.ensure_masks(conn, &spec, k);
        }
    }

    fn compose_dirty_strips(
        &mut self,
        conn: &RustConnection,
        win: Window,
        scene: HaloScene<'_>,
    ) -> Result<(), String> {
        let (mask_key, spec_opt) = match self.windows.get(&win) {
            Some(hw) => (hw.mask_key, hw.spec),
            None => return Ok(()),
        };
        let Some(mask_key) = mask_key else {
            return Ok(());
        };
        if !self.masks.contains_key(&mask_key) {
            let spec = spec_opt.ok_or_else(|| "missing shadow spec".to_string())?;
            self.ensure_masks(conn, &spec, mask_key)?;
        }
        let win_pos = scene.stacked.iter().position(|&w| w == win);
        if let Some(limit) = win_pos {
            self.ensure_lower_masks(conn, scene.stacked, limit);
        }
        let Some(mask_entry) = self.masks.get(&mask_key) else {
            return Err("missing A8 mask".into());
        };
        let a_mask_pics = mask_entry.pics;
        let black_pic = self.black_pic.ok_or_else(|| "missing black_pic".to_string())?;
        let gc24 = self.gc24.ok_or_else(|| "missing gc24".to_string())?;
        let (dirty, geoms, back_pms, max_w, max_h) = {
            let Some(hw) = self.windows.get(&win) else {
                return Ok(());
            };
            let mut mw = 1i32;
            let mut mh = 1i32;
            for (i, g) in hw.geoms.iter().enumerate() {
                if hw.dirty[i] {
                    mw = mw.max(g.w.max(1));
                    mh = mh.max(g.h.max(1));
                }
            }
            (
                hw.dirty,
                hw.geoms,
                [
                    hw.backing[0].as_ref().map(|b| b.pixmap),
                    hw.backing[1].as_ref().map(|b| b.pixmap),
                    hw.backing[2].as_ref().map(|b| b.pixmap),
                    hw.backing[3].as_ref().map(|b| b.pixmap),
                ],
                mw,
                mh,
            )
        };
        if !dirty.iter().any(|&d| d) {
            return Ok(());
        }

        let need_scratch = self
            .strip_scratch
            .as_ref()
            .is_none_or(|s| s.cap_w < max_w || s.cap_h < max_h);
        if need_scratch {
            if let Some(old) = self.strip_scratch.take() {
                old.free(conn);
            }
            self.strip_scratch = Some(StripSurface::create(
                conn,
                self.root,
                self.root_depth,
                self.rgb24_format,
                max_w,
                max_h,
            )?);
        }
        let (scratch_pm, scratch_pic) = {
            let s = self
                .strip_scratch
                .as_ref()
                .ok_or_else(|| "missing strip_scratch".to_string())?;
            (s.pixmap, s.pic)
        };

        let mut new_holes: [Option<Vec<Rect>>; 4] = [None, None, None, None];
        for i in 0..4 {
            if !dirty[i] {
                continue;
            }
            let Some(dst_pm) = back_pms[i] else { continue };
            let g = geoms[i];
            // P4: Compose 100% offscreen into strip_scratch before a single atomic CopyArea into
            // hw.backing[i] (which is bound as background_pixmap), preventing mid-compose Expose
            // from ever flashing unshadowed/partial pixels.
            let holes = self.compose_rect_into(conn, scratch_pic, (0, 0), g, (win, win_pos), scene);
            render::composite(
                conn,
                PictOp::OVER,
                black_pic,
                a_mask_pics[i],
                scratch_pic,
                0,
                0,
                0,
                0,
                0,
                0,
                g.w.max(1) as u16,
                g.h.max(1) as u16,
            )
            .map_err(|e| format!("halo mask composite: {e}"))?;
            conn.copy_area(
                scratch_pm,
                dst_pm,
                gc24,
                0,
                0,
                0,
                0,
                g.w.max(1) as u16,
                g.h.max(1) as u16,
            )
            .map_err(|e| format!("halo scratch blit: {e}"))?;
            new_holes[i] = Some(holes);
            self.compose_count += 1;
        }
        if let Some(hw) = self.windows.get_mut(&win) {
            for (i, slot) in new_holes.into_iter().enumerate() {
                if let Some(h) = slot {
                    hw.pending_holes[i] = h;
                }
            }
        }
        Ok(())
    }

    fn compose_rect_into(
        &self,
        conn: &RustConnection,
        dst_pic: Picture,
        dst_off: (i32, i32),
        screen_rect: Rect,
        upper: (Window, Option<usize>),
        scene: HaloScene<'_>,
    ) -> Vec<Rect> {
        let (dst_off_x, dst_off_y) = dst_off;
        let (upper_win, upper_pos) = upper;
        let (clients, stacked, fallback_bg) = (scene.clients, scene.stacked, scene.fallback_bg);
        let mut holes: Vec<Rect> = Vec::new();
        let Some(black_pic) = self.black_pic else { return holes };
        let fill_color = Color {
            red: u16::from(fallback_bg.0) * 257,
            green: u16::from(fallback_bg.1) * 257,
            blue: u16::from(fallback_bg.2) * 257,
            alpha: 65535,
        };
        let fill_dst = || {
            let _ = render::fill_rectangles(
                conn,
                PictOp::SRC,
                dst_pic,
                fill_color,
                &[Rectangle {
                    x: dst_off_x as i16,
                    y: dst_off_y as i16,
                    width: screen_rect.w.max(1) as u16,
                    height: screen_rect.h.max(1) as u16,
                }],
            );
        };
        match self.desktop.as_ref() {
            Some(DesktopSource::RootPixmap { pic: desk_pic, rect: desk_rect, .. }) => {
                if let Some(inter) = screen_rect.intersect(*desk_rect) {
                    if inter != screen_rect {
                        fill_dst();
                    }
                    let _ = render::composite(
                        conn,
                        PictOp::SRC,
                        *desk_pic,
                        x11rb::NONE,
                        dst_pic,
                        (inter.x - desk_rect.x) as i16,
                        (inter.y - desk_rect.y) as i16,
                        0,
                        0,
                        (dst_off_x + (inter.x - screen_rect.x)) as i16,
                        (dst_off_y + (inter.y - screen_rect.y)) as i16,
                        inter.w as u16,
                        inter.h as u16,
                    );
                } else {
                    fill_dst();
                }
            }
            Some(DesktopSource::Clients(list)) => {
                let fully_covered = list
                    .iter()
                    .any(|d| screen_rect.intersect(d.rect) == Some(screen_rect));
                if !fully_covered {
                    fill_dst();
                }
                for d in list {
                    if let Some(inter) = screen_rect.intersect(d.rect) {
                        let _ = render::composite(
                            conn,
                            PictOp::SRC,
                            d.pic,
                            x11rb::NONE,
                            dst_pic,
                            (inter.x - d.rect.x) as i16,
                            (inter.y - d.rect.y) as i16,
                            0,
                            0,
                            (dst_off_x + (inter.x - screen_rect.x)) as i16,
                            (dst_off_y + (inter.y - screen_rect.y)) as i16,
                            inter.w as u16,
                            inter.h as u16,
                        );
                    }
                }
            }
            None => fill_dst(),
        }

        let Some(limit) = upper_pos else {
            return holes;
        };
        for &b_win in &stacked[..limit] {
            if b_win == upper_win {
                continue;
            }
            let Some(bc) = clients.get(&b_win) else { continue };
            if !bc.shown || !bc.client_mapped || bc.state.hidden || bc.kind == crate::client::WinType::Desktop {
                continue;
            }

            // (a) B's own shadow strips below A.
            if let Some(bhw) = self.windows.get(&b_win).filter(|h| h.shown) {
                if let (Some(b_key), Some(b_spec)) = (bhw.mask_key, bhw.spec) {
                    let b_bbox = frame::shadow_bbox(b_spec.outer, b_spec.pads);
                    if b_bbox.intersect(screen_rect).is_some() {
                        if let Some(b_masks) = self.masks.get(&b_key) {
                            for bi in 0..4 {
                                if let Some(inter) = bhw.geoms[bi].intersect(screen_rect) {
                                    let _ = render::composite(
                                        conn,
                                        PictOp::OVER,
                                        black_pic,
                                        b_masks.pics[bi],
                                        dst_pic,
                                        0,
                                        0,
                                        (inter.x - bhw.geoms[bi].x) as i16,
                                        (inter.y - bhw.geoms[bi].y) as i16,
                                        (dst_off_x + (inter.x - screen_rect.x)) as i16,
                                        (dst_off_y + (inter.y - screen_rect.y)) as i16,
                                        inter.w as u16,
                                        inter.h as u16,
                                    );
                                }
                            }
                        }
                    }
                }
            }

            // (b) B's frame content clipped to B's exact bounding shape (if rounded/shaped).
            // P2: If B is unleased/bypass/unmanaged, record the strip-local intersection so it is
            // XShape-subtracted from the strip instead of letting deeper windows bleed through B.
            if let Some(inter) = bc.outer.intersect(screen_rect) {
                let local_inter = Rect::new(
                    inter.x - screen_rect.x,
                    inter.y - screen_rect.y,
                    inter.w,
                    inter.h,
                );
                if let Some(u) = self.underlays.get(&b_win) {
                    let dx = (dst_off_x + local_inter.x) as i16;
                    let dy = (dst_off_y + local_inter.y) as i16;
                    let sx = (inter.x - bc.outer.x) as i16;
                    let sy = (inter.y - bc.outer.y) as i16;
                    if let Some(reg) = u.shape_region {
                        let _ = xfixes::set_picture_clip_region(
                            conn,
                            dst_pic,
                            reg,
                            (dst_off_x + (bc.outer.x - screen_rect.x)) as i16,
                            (dst_off_y + (bc.outer.y - screen_rect.y)) as i16,
                        );
                        let _ = render::composite(
                            conn,
                            PictOp::SRC,
                            u.pic,
                            x11rb::NONE,
                            dst_pic,
                            sx,
                            sy,
                            0,
                            0,
                            dx,
                            dy,
                            inter.w as u16,
                            inter.h as u16,
                        );
                        let _ = xfixes::set_picture_clip_region(conn, dst_pic, x11rb::NONE, 0, 0);
                    } else {
                        let _ = render::composite(
                            conn,
                            PictOp::SRC,
                            u.pic,
                            x11rb::NONE,
                            dst_pic,
                            sx,
                            sy,
                            0,
                            0,
                            dx,
                            dy,
                            inter.w as u16,
                            inter.h as u16,
                        );
                        if !holes.is_empty() {
                            subtract_rect_from_slice(&mut holes, local_inter);
                        }
                    }
                } else {
                    holes.push(local_inter);
                }
            }
        }
        holes
    }
}

#[inline]
fn is_a8_format(f: &Pictforminfo) -> bool {
    f.type_ == PictType::DIRECT
        && f.depth == 8
        && f.direct.alpha_mask == 0xff
        && f.direct.red_mask == 0
        && f.direct.green_mask == 0
        && f.direct.blue_mask == 0
}

/// Pure helper: simulate XRender `OVER` of `(0,0,0,255)` masked by `a8` onto `bg`.
#[inline]
pub fn xrender_over_black_a8(bg: Rgb, a8: u8) -> Rgb {
    if a8 == 0 {
        return bg;
    }
    let keep = 255u32 - u32::from(a8);
    let ch = |v: u8| ((u32::from(v) * keep + 127) / 255) as u8;
    (ch(bg.0), ch(bg.1), ch(bg.2))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nfua_ui::math_ui::{t91_apply_shadow_rgb, t91_shadow_alpha, t91_shadow_pads};

    #[test]
    fn t91_a8_masks_match_math_ui_within_1_lsb_and_hit_zero_at_outer_edges() {
        for scale in [1.0f32, 1.5, 2.0] {
            let pads = t91_shadow_pads(scale);
            let outer = Rect::new(100, 120, 440, 300);
            let r_f = 23.6 * scale;
            let patch = frame::g2_corner_patch_side_f(r_f);
            let spec = ShadowSpec {
                outer,
                pads,
                inset_t: patch.min(outer.h / 2 - 1),
                inset_b: patch.min(outer.h / 2 - 1),
                r_f,
                g2: false,
                active: true,
                scale,
            };
            let bufs = build_a8_strip_masks(&spec, 4);
            let fade_px = t91_edge_fade_px(scale);
            let local_outer = Rect::new(0, 0, outer.w, outer.h);
            let geoms = frame::shadow_strip_geoms(local_outer, pads, spec.inset_t, spec.inset_b);

            // Outer edges must be literal 0 alpha -> exact 255 on white.
            for py in 0..bufs[0].h {
                assert_eq!(bufs[0].data[(py as usize) * bufs[0].stride], 0);
                assert_eq!(bufs[0].data[(py as usize) * bufs[0].stride + (bufs[0].w as usize - 1)], 0);
            }
            for px in 0..bufs[0].w as usize {
                assert_eq!(bufs[0].data[px], 0);
                let bot_last = ((bufs[1].h as usize) - 1) * bufs[1].stride + px;
                assert_eq!(bufs[1].data[bot_last], 0);
            }
            for py in 0..bufs[2].h as usize {
                assert_eq!(bufs[2].data[py * bufs[2].stride], 0);
                assert_eq!(bufs[3].data[py * bufs[3].stride + (bufs[3].w as usize - 1)], 0);
            }

            // Every pixel across all 4 strips matches analytical T91 within <= 1 LSB on white & mid-gray.
            let mut max_diff = 0i32;
            for s in 0..4 {
                let gr = geoms[s];
                for py in 0..gr.h {
                    for px in 0..gr.w {
                        if s == 0 && py >= pads.2 && px >= pads.0 && px < gr.w - pads.1 {
                            continue;
                        }
                        if s == 1 && py < spec.inset_b && px >= pads.0 && px < gr.w - pads.1 {
                            continue;
                        }
                        let a8 = bufs[s].data[(py as usize) * bufs[s].stride + (px as usize)];
                        let dist_out = match s {
                            0 => py.min(px).min(gr.w - 1 - px),
                            1 => (gr.h - 1 - py).min(px).min(gr.w - 1 - px),
                            2 => px,
                            _ => gr.w - 1 - px,
                        };
                        let fade = t91_edge_fade_factor(dist_out, fade_px);
                        let lx = (gr.x + px) as f32 + 0.5;
                        let ly = (gr.y + py) as f32 + 0.5;
                        let alpha = t91_shadow_alpha(lx, ly, outer.w as f32, outer.h as f32, r_f, scale, true, fade);
                        for bg in [(255, 255, 255), (128, 140, 160), (24, 30, 42)] {
                            let xr = xrender_over_black_a8(bg, a8);
                            let ref_px = t91_apply_shadow_rgb(bg, alpha, px, py);
                            let d = (i32::from(xr.0) - i32::from(ref_px.0))
                                .abs()
                                .max((i32::from(xr.1) - i32::from(ref_px.1)).abs())
                                .max((i32::from(xr.2) - i32::from(ref_px.2)).abs());
                            max_diff = max_diff.max(d);
                        }
                    }
                }
            }
            assert!(max_diff <= 1, "scale {scale}: max_diff={max_diff} > 1 LSB");
        }
    }

    #[test]
    fn mask_key_is_position_invariant_for_zero_rebuild_drag() {
        let k1 = MaskKey::from_spec(&ShadowSpec {
            outer: Rect::new(100, 100, 800, 600),
            pads: (24, 24, 16, 32),
            inset_t: 48,
            inset_b: 48,
            r_f: 47.2,
            g2: false,
            active: true,
            scale: 2.0,
        });
        let k2 = MaskKey::from_spec(&ShadowSpec {
            outer: Rect::new(1450, 720, 800, 600),
            pads: (24, 24, 16, 32),
            inset_t: 48,
            inset_b: 48,
            r_f: 47.2,
            g2: false,
            active: true,
            scale: 2.0,
        });
        assert_eq!(k1, k2, "pure translation must reuse the exact same A8 masks");
    }

    #[test]
    fn g2_patch_side_and_hole_subtraction_match_spec() {
        assert_eq!(frame::corner_patch_side_for_f(23.6 * 2.0, true), 77);
        let full = Rect::new(0, 0, 100, 40);
        let hole = Rect::new(20, 0, 50, 40);
        let kept = subtract_rects(full, &[hole]);
        assert_eq!(kept, vec![Rect::new(0, 0, 20, 40), Rect::new(70, 0, 30, 40)]);
        assert!(subtract_rects(full, &[full]).is_empty());
    }

    #[test]
    fn underlay_lease_predicate_excludes_self_above_and_non_overlapping() {
        let a_win = 10;
        let b_win = 20;
        let c_win = 30;
        let upper_halos = [(a_win, 2usize, Rect::new(200, 200, 400, 300))];

        // Strictly below A and overlapping A's shadow_bbox -> leased.
        assert!(underlay_needed_by_any(b_win, Rect::new(100, 100, 200, 200), true, 1, &upper_halos));
        // A itself -> never leased for its own shadow!
        assert!(!underlay_needed_by_any(a_win, Rect::new(200, 200, 300, 200), true, 2, &upper_halos));
        // Strictly above A -> never leased for A's shadow!
        assert!(!underlay_needed_by_any(c_win, Rect::new(200, 200, 200, 200), true, 3, &upper_halos));
        // Disjoint from A's shadow_bbox -> never leased!
        assert!(!underlay_needed_by_any(b_win, Rect::new(700, 700, 200, 200), true, 1, &upper_halos));
        // Bypass / fullscreen / unshown -> never leased!
        assert!(!underlay_needed_by_any(b_win, Rect::new(200, 200, 200, 200), false, 1, &upper_halos));
    }

    #[test]
    fn extra_halo_union_preserves_shadow_margin_for_underlays() {
        let b_win = 20;
        let a_win = 10;
        let stacked = [b_win, a_win];
        let pads = t91_shadow_pads(2.0);
        let a_outer = Rect::new(500, 300, 400, 300);
        let a_shadow_bbox = frame::shadow_bbox(a_outer, pads);
        // B sits strictly inside A's left shadow margin (`shadow_bbox \ a_outer`), disjoint from `a_outer`.
        let b_outer = Rect::new(a_shadow_bbox.x, 340, a_outer.x - a_shadow_bbox.x, 200);
        assert!(b_outer.w > 0);
        assert!(b_outer.intersect(a_outer).is_none());
        assert!(b_outer.intersect(a_shadow_bbox).is_some());

        let mut upper_halos = vec![(a_win, 1usize, a_shadow_bbox)];
        merge_upper_halo(&mut upper_halos, &stacked, Some((a_win, a_outer)));
        assert_eq!(upper_halos[0].2, a_shadow_bbox);
        assert!(underlay_needed_by_any(b_win, b_outer, true, 0, &upper_halos));
    }

    #[test]
    fn z_order_multi_window_strip_clipping_and_coord_translation_are_exact() {
        let pads = t91_shadow_pads(2.0);
        let b_outer = Rect::new(200, 200, 500, 400);
        let a_outer = Rect::new(450, 150, 500, 350);
        let b_strips = frame::shadow_strip_geoms(b_outer, pads, 48, 48);
        let a_strips = frame::shadow_strip_geoms(a_outer, pads, 48, 48);

        // A's Bottom strip [1] overlaps both B's outer rect AND B's Right strip [3]!
        let a_bot = a_strips[1];
        let inter_b_outer = a_bot.intersect(b_outer).expect("A bottom shadow overlaps B outer");
        assert!(inter_b_outer.x >= b_outer.x && inter_b_outer.right() <= b_outer.right());
        assert!(inter_b_outer.y >= a_bot.y && inter_b_outer.bottom() <= a_bot.bottom());
        // Local offsets into B and into A's strip are strictly non-negative and within bounds.
        assert!(inter_b_outer.x - b_outer.x >= 0);
        assert!(inter_b_outer.y - b_outer.y >= 0);
        assert!(inter_b_outer.x - a_bot.x >= 0);
        assert!(inter_b_outer.y - a_bot.y >= 0);

        let inter_b_right = a_bot.intersect(b_strips[3]).expect("A bottom shadow overlaps B right shadow");
        assert!(inter_b_right.x - b_strips[3].x >= 0);
        assert!(inter_b_right.y - b_strips[3].y >= 0);
        assert!(inter_b_right.x - a_bot.x >= 0);
        assert!(inter_b_right.y - a_bot.y >= 0);
    }

    #[test]
    fn zero_get_image_root_and_fullscreen_epoch_teardown_contract() {
        let halo_src = include_str!("halo.rs").split("#[cfg(test)]").next().unwrap();
        let wm_src = include_str!("wm.rs").split("#[cfg(test)]").next().unwrap();
        let frame_src = include_str!("frame.rs").split("#[cfg(test)]").next().unwrap();
        // Only capture_corner_backdrops in halo.rs calls get_image, strictly on private dst_pm.
        assert_eq!(halo_src.matches("get_image(").count(), 1);
        assert!(halo_src.contains("dst_pm,\n                0,"));
        // wm.rs only calls get_image on frame_win (for interior corner color sampling), never root.
        assert!(!wm_src.contains("self.x.root,\n                x0"));
        assert!(!wm_src.contains("capture_root_rects_into"));
        assert!(!wm_src.contains("refresh_backdrop_for"));
        assert!(!frame_src.contains("render_shadow_strips_to_shm"));
        // Verify fullscreen teardown increments halo_epoch, clears flush_due, and releases all leases.
        let fs_body = halo_src.split("pub fn set_fullscreen_suspend(").nth(1).unwrap();
        let fs_body = &fs_body[..fs_body.find("\n    }\n").unwrap()];
        assert!(fs_body.contains("self.halo_epoch = self.halo_epoch.wrapping_add(1);"));
        assert!(fs_body.contains("self.flush_due = None;"));
        assert!(fs_body.contains("self.release_all_leases(conn);"));
    }
}
