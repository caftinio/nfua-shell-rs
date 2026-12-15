//! Shared core library for NFUA OS Rust shell daemons.
//!
//! Mirrors `nfua_common` contracts: XDG paths, atomic JSON config, shell theme &
//! font smoothing, Unix socket IPC + single-instance locking, CLI hooks
//! (`--status`, `--get`, `--set`, `--keys`, `--quit`), X11 helpers with RAII grab
//! guards, and fail-closed session lock detection.

pub mod a11y;
pub mod agent_gate;
pub mod assets;
pub mod cli;
pub mod clipboard;
pub mod color_picker;
pub mod config;
pub mod context_menu;
pub mod dialogs;
pub mod display_hz;
pub mod edid;
pub mod filmstrip;
pub mod glass;
pub mod glx_dl;
pub mod hdr;
pub mod i18n;
pub mod icon_loader;
pub mod inotify;
pub mod input_timing;
pub mod ipc;
pub mod lockwatch;
pub mod modern_ui;
pub mod monitor_scale;
pub mod net;
pub mod native_icons;
pub mod paths;
pub mod protected;
pub mod pulse;
pub mod scrollbar;
pub mod session;
pub mod shm_surface;
pub mod simd;
pub mod snap;
pub mod table_cols;
pub mod test_env;
pub mod text;
pub mod theme;
pub mod themes_gallery;
pub mod wheel;
pub mod window_geom;
pub mod window_icon;
pub mod x11;
pub mod xcursor;
pub mod xdnd;
pub mod xkb;

pub use table_cols::{allocate_table_cols, allocate_table_cols_into, col_visible};
pub use test_env::ScaleTestGuard;
