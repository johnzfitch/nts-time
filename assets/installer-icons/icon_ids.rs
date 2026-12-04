//! Win32 resource IDs and `ImageList` indices for the `nts-time` installer icon set.
//! Matches `resource_ids.h`. build.rs embeds the icons and strips the setup window uses;
//! the full set is cut from `assets/nts-time-installer-icons.png`.

/// Total number of icons in the installer icon set and each `ImageList` strip.
pub const ICON_COUNT: usize = 20;

// Multi-size `.ico` resource IDs (`IDI_APP_LOGO` is the primary `.exe` shell icon).
pub const IDI_APP_LOGO: u16 = 101;
pub const IDI_INSTALL: u16 = 102;
pub const IDI_UNINSTALL: u16 = 103;
pub const IDI_REPAIR_SETTINGS: u16 = 104;
pub const IDI_ADMIN_SHIELD: u16 = 105;
pub const IDI_FOLDER: u16 = 106;
pub const IDI_LICENSE: u16 = 107;
pub const IDI_CHECKLIST: u16 = 108;
pub const IDI_LOG_FILE: u16 = 109;
pub const IDI_HARD_DRIVE: u16 = 110;
pub const IDI_NTS_SERVERS: u16 = 111;
pub const IDI_SECURITY_LOCK: u16 = 112;
pub const IDI_SCHEDULED_TASK: u16 = 113;
pub const IDI_BACKUP_RESTORE: u16 = 114;
pub const IDI_TERMINAL: u16 = 115;
pub const IDI_STATUS_SUCCESS: u16 = 116;
pub const IDI_STATUS_WARNING: u16 = 117;
pub const IDI_STATUS_ERROR: u16 = 118;
pub const IDI_STATUS_INFO: u16 = 119;
pub const IDI_SYNC_REFRESH: u16 = 120;

// 32-bit BGRA `ImageList` horizontal strip `BITMAP` resource IDs.
pub const IDB_IMAGELIST_16: u16 = 201;
pub const IDB_IMAGELIST_20: u16 = 202;
pub const IDB_IMAGELIST_24: u16 = 203;
pub const IDB_IMAGELIST_32: u16 = 204;
pub const IDB_IMAGELIST_48: u16 = 205;
pub const IDB_IMAGELIST_64: u16 = 206;

// 0-based icon indices inside every `imagelist-{size}.bmp` / `.png` strip.
pub const IMG_APP_LOGO: i32 = 0;
pub const IMG_INSTALL: i32 = 1;
pub const IMG_UNINSTALL: i32 = 2;
pub const IMG_REPAIR_SETTINGS: i32 = 3;
pub const IMG_ADMIN_SHIELD: i32 = 4;
pub const IMG_FOLDER: i32 = 5;
pub const IMG_LICENSE: i32 = 6;
pub const IMG_CHECKLIST: i32 = 7;
pub const IMG_LOG_FILE: i32 = 8;
pub const IMG_HARD_DRIVE: i32 = 9;
pub const IMG_NTS_SERVERS: i32 = 10;
pub const IMG_SECURITY_LOCK: i32 = 11;
pub const IMG_SCHEDULED_TASK: i32 = 12;
pub const IMG_BACKUP_RESTORE: i32 = 13;
pub const IMG_TERMINAL: i32 = 14;
pub const IMG_STATUS_SUCCESS: i32 = 15;
pub const IMG_STATUS_WARNING: i32 = 16;
pub const IMG_STATUS_ERROR: i32 = 17;
pub const IMG_STATUS_INFO: i32 = 18;
pub const IMG_SYNC_REFRESH: i32 = 19;

/// Returns `(bitmap_resource_id, icon_px)` for the closest small-icon `ImageList` strip
/// at the given Windows DPI (e.g. from `GetDpiForWindow`; 96 DPI = 100%).
#[must_use]
pub const fn small_imagelist_for_dpi(dpi: u32) -> (u16, i32) {
    if dpi >= 192 {
        (IDB_IMAGELIST_32, 32)
    } else if dpi >= 144 {
        (IDB_IMAGELIST_24, 24)
    } else if dpi >= 120 {
        (IDB_IMAGELIST_20, 20)
    } else {
        (IDB_IMAGELIST_16, 16)
    }
}

/// Returns `(bitmap_resource_id, icon_px)` for the closest standard/wizard-icon `ImageList` strip
/// at the given Windows DPI (96 DPI = 100%).
#[must_use]
pub const fn standard_imagelist_for_dpi(dpi: u32) -> (u16, i32) {
    if dpi >= 192 {
        (IDB_IMAGELIST_64, 64)
    } else if dpi >= 144 {
        (IDB_IMAGELIST_48, 48)
    } else {
        (IDB_IMAGELIST_32, 32)
    }
}
