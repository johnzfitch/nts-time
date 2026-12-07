//! The window nts-time shows when it is started from Explorer, Settings > Apps or a UAC
//! prompt rather than from a terminal: setup and uninstall as a list of steps, and the state
//! of an installed copy. Plain Win32 with comctl32 6 (from the manifest), no framework.
//!
//! The steps run on a worker thread and report through `Sink`, which queues each event and
//! wakes the window; the window only ever reads that queue. While steps run the window cannot
//! be closed: setup stopped between "Windows time sync off" and "task on" would leave the PC
//! with no time source.

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};

use windows_sys::Win32::Foundation::{COLORREF, FALSE, HWND, LPARAM, LRESULT, RECT, TRUE, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, COLOR_3DFACE, COLOR_GRAYTEXT, COLOR_WINDOW, COLOR_WINDOWTEXT, CreateFontIndirectW,
    DT_CALCRECT, DT_END_ELLIPSIS, DT_NOPREFIX, DT_SINGLELINE, DT_WORDBREAK, DeleteObject,
    DrawTextW, EndPaint, FillRect, GetDC, GetMonitorInfoW, GetSysColor, GetSysColorBrush, HDC,
    HFONT, InvalidateRect, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow, PAINTSTRUCT,
    ReleaseDC, SelectObject, SetBkColor, SetTextColor,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::{
    BCM_SETSHIELD, DRAWITEMSTRUCT, HIMAGELIST, ICC_LISTVIEW_CLASSES, ICC_PROGRESS_CLASS,
    ICC_STANDARD_CLASSES, ILD_TRANSPARENT, INITCOMMONCONTROLSEX, ImageList_Destroy, ImageList_Draw,
    ImageList_LoadImageW, InitCommonControlsEx, LVCF_WIDTH, LVCOLUMNW, LVIF_IMAGE, LVIF_TEXT,
    LVITEMW, LVM_ENSUREVISIBLE, LVM_GETITEMCOUNT, LVM_GETITEMW, LVM_INSERTCOLUMNW, LVM_INSERTITEMW,
    LVM_SETCOLUMNWIDTH, LVM_SETEXTENDEDLISTVIEWSTYLE, LVM_SETIMAGELIST, LVM_SETITEMTEXTW,
    LVM_SETITEMW, LVS_EX_DOUBLEBUFFER, LVS_EX_FULLROWSELECT, LVS_NOCOLUMNHEADER,
    LVS_OWNERDRAWFIXED, LVS_REPORT, LVS_SHAREIMAGELISTS, LVS_SINGLESEL, LVSIL_SMALL,
    LoadIconWithScaleDown, MEASUREITEMSTRUCT, ODT_LISTVIEW, PBM_SETMARQUEE, PBS_MARQUEE,
    PROGRESS_CLASSW, WC_LISTVIEWW,
};
use windows_sys::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, GetDpiForWindow, SystemParametersInfoForDpi,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetFocus};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    BS_DEFPUSHBUTTON, BS_PUSHBUTTON, CREATESTRUCTW, CW_USEDEFAULT, CreateWindowExW, DI_NORMAL,
    DefWindowProcW, DestroyIcon, DestroyWindow, DispatchMessageW, DrawIconEx, EnableMenuItem,
    GWLP_USERDATA, GetClientRect, GetMessageW, GetSystemMenu, GetWindowLongPtrW, HICON, IDC_ARROW,
    IDCANCEL, IDOK, IMAGE_BITMAP, IsDialogMessageW, LR_CREATEDIBSECTION, LoadCursorW,
    MB_ICONINFORMATION, MB_ICONWARNING, MB_OK, MF_BYCOMMAND, MF_ENABLED, MF_GRAYED, MSG,
    MessageBoxW, NONCLIENTMETRICSW, PostMessageW, PostQuitMessage, RegisterClassExW, SC_CLOSE,
    SPI_GETNONCLIENTMETRICS, SW_SHOW, SW_SHOWNORMAL, SWP_NOACTIVATE, SWP_NOZORDER,
    SetForegroundWindow, SetWindowLongPtrW, SetWindowPos, SetWindowTextW, ShowWindow,
    TranslateMessage, WM_APP, WM_CLOSE, WM_COMMAND, WM_CREATE, WM_CTLCOLORBTN, WM_CTLCOLORSTATIC,
    WM_DESTROY, WM_DPICHANGED, WM_DRAWITEM, WM_ERASEBKGND, WM_MEASUREITEM, WM_NCCREATE, WM_PAINT,
    WM_PRINTCLIENT, WM_SETFONT, WNDCLASSEXW, WS_CAPTION, WS_CHILD, WS_CLIPCHILDREN, WS_MINIMIZEBOX,
    WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
};

use super::acl::wide;

#[allow(dead_code)]
#[path = "../../assets/installer-icons/icon_ids.rs"]
mod icon_ids;
pub use icon_ids::*;

/// The look of a finished step or a status line.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Mark {
    Done,
    Warning,
    Failed,
}

impl Mark {
    fn image(self) -> i32 {
        match self {
            Mark::Done => IMG_STATUS_SUCCESS,
            Mark::Warning => IMG_STATUS_WARNING,
            Mark::Failed => IMG_STATUS_ERROR,
        }
    }
    fn icon(self) -> u16 {
        match self {
            Mark::Done => IDI_STATUS_SUCCESS,
            Mark::Warning => IDI_STATUS_WARNING,
            Mark::Failed => IDI_STATUS_ERROR,
        }
    }
}

/// What the steps report, in order.
pub enum Event {
    /// A step starts; its text may be replaced by `Progress` until it ends.
    Begin(String),
    Progress(String),
    End(Mark, String),
    /// A sentence after the steps.
    Say(String),
    /// The work is over: the headline and how it went.
    Finished(Mark, String),
}

/// The worker's end of the window: cheap to clone, safe to use from any thread.
#[derive(Clone)]
pub struct Sink {
    tx: Sender<Event>,
    hwnd: usize,
}

impl Sink {
    pub fn send(&self, event: Event) {
        if self.tx.send(event).is_ok() {
            unsafe { PostMessageW(self.hwnd as HWND, WM_EVENTS, 0, 0) };
        }
    }
}

/// One line of the status page.
pub struct Row {
    pub image: i32,
    pub label: String,
    pub value: String,
}

/// A button that hands over to an elevated copy of this program.
#[derive(Clone, Copy, PartialEq)]
pub enum Action {
    Update,
    Uninstall,
}

/// What the window shows.
pub enum Page {
    /// Setup or uninstall: steps appear as the work reports them.
    Steps { title: String, subtitle: String },
    /// An installed copy: fixed lines and the actions offered.
    Status {
        title: String,
        subtitle: String,
        rows: Vec<Row>,
        actions: Vec<Action>,
    },
}

/// The steps, run on a worker thread with the window's sink. Returns how they went and the
/// headline to show.
pub type Work = Box<dyn FnOnce(Sink) -> (Mark, String) + Send>;

const WM_EVENTS: u32 = WM_APP + 1;
/// Static control styles (WinUser.h).
const SS_LEFT: u32 = 0x0;
const SS_NOPREFIX: u32 = 0x80;
const ID_LOG: i32 = 101;
const ID_UPDATE: i32 = 102;
const ID_UNINSTALL: i32 = 103;

/// Layout in device-independent pixels (96 DPI).
const WIDTH: i32 = 680;
const HEIGHT: i32 = 560;
const MARGIN: i32 = 20;
const HEADER_ICON: i32 = 48;
const GAP: i32 = 12;
const FOOTER: i32 = 56;
const BUTTON_HEIGHT: i32 = 28;
const BUTTON_MIN: i32 = 92;
/// Row icons: the image strips that are embedded, smallest first.
const STRIPS: [(u16, i32); 4] = [
    (IDB_IMAGELIST_20, 20),
    (IDB_IMAGELIST_24, 24),
    (IDB_IMAGELIST_32, 32),
    (IDB_IMAGELIST_48, 48),
];

fn resource(id: u16) -> *const u16 {
    id as usize as *const u16
}

fn instance() -> windows_sys::Win32::Foundation::HINSTANCE {
    unsafe { GetModuleHandleW(std::ptr::null()) }
}

/// A plain message box, for the few outcomes that need no window of their own (approval
/// declined, say).
pub fn message(text: &str, warning: bool) {
    let (text, title) = (wide(text), wide("nts-time"));
    let icon = if warning {
        MB_ICONWARNING
    } else {
        MB_ICONINFORMATION
    };
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            title.as_ptr(),
            MB_OK | icon,
        )
    };
}

struct Step {
    label: String,
    mark: Option<Mark>,
}

struct State {
    hwnd: HWND,
    dpi: u32,
    title: String,
    subtitle: String,
    header_icon: u16,
    running: bool,
    finished: Option<Mark>,
    says: Vec<String>,
    steps: Vec<Step>,
    rows: Vec<Row>,
    actions: Vec<Action>,
    rx: Option<Receiver<Event>>,
    log: Option<PathBuf>,
    // Controls and the resources that depend on the DPI.
    title_label: HWND,
    subtitle_label: HWND,
    list: HWND,
    progress: HWND,
    buttons: Vec<(i32, HWND)>,
    font: HFONT,
    title_font: HFONT,
    images: HIMAGELIST,
    /// Pixel size of the row icons in `images`.
    image_px: i32,
    icon: HICON,
}

impl State {
    fn px(&self, dip: i32) -> i32 {
        dip * self.dpi as i32 / 96
    }

    /// Fonts, row icons and the header icon for the current DPI.
    fn load_resources(&mut self) {
        unsafe {
            self.free_resources();
            let mut metrics: NONCLIENTMETRICSW = std::mem::zeroed();
            metrics.cbSize = std::mem::size_of::<NONCLIENTMETRICSW>() as u32;
            SystemParametersInfoForDpi(
                SPI_GETNONCLIENTMETRICS,
                metrics.cbSize,
                &mut metrics as *mut _ as *mut _,
                0,
                self.dpi,
            );
            let mut body = metrics.lfMessageFont;
            self.font = CreateFontIndirectW(&body);
            body.lfHeight = body.lfHeight * 3 / 2;
            body.lfWeight = 600;
            self.title_font = CreateFontIndirectW(&body);

            // Rows a little taller than the text: 24 px icons at 100 %.
            let want = self.px(24);
            let (strip, size) = STRIPS
                .iter()
                .copied()
                .rfind(|&(_, s)| s <= want)
                .unwrap_or(STRIPS[0]);
            self.image_px = size;
            self.images = ImageList_LoadImageW(
                instance(),
                resource(strip),
                size,
                0,
                0xFFFF_FFFF as COLORREF, // CLR_NONE: the strips carry alpha
                IMAGE_BITMAP,
                LR_CREATEDIBSECTION,
            );
            self.load_header_icon();
        }
        for hwnd in [self.title_label, self.subtitle_label, self.list]
            .into_iter()
            .chain(self.buttons.iter().map(|b| b.1))
        {
            if !hwnd.is_null() {
                let font = if hwnd == self.title_label {
                    self.title_font
                } else {
                    self.font
                };
                unsafe {
                    windows_sys::Win32::UI::WindowsAndMessaging::SendMessageW(
                        hwnd,
                        WM_SETFONT,
                        font as usize,
                        1,
                    )
                };
            }
        }
        if !self.list.is_null() {
            send(
                self.list,
                LVM_SETIMAGELIST,
                LVSIL_SMALL as usize,
                self.images,
            );
        }
    }

    fn load_header_icon(&mut self) {
        unsafe {
            if !self.icon.is_null() {
                DestroyIcon(self.icon);
            }
            let size = self.px(HEADER_ICON);
            let mut icon: HICON = std::ptr::null_mut();
            LoadIconWithScaleDown(
                instance(),
                resource(self.header_icon),
                size,
                size,
                &mut icon,
            );
            self.icon = icon;
        }
    }

    fn free_resources(&mut self) {
        unsafe {
            for font in [self.font, self.title_font] {
                if !font.is_null() {
                    DeleteObject(font);
                }
            }
            if self.images != 0 {
                ImageList_Destroy(self.images);
            }
            if !self.icon.is_null() {
                DestroyIcon(self.icon);
            }
        }
        self.font = std::ptr::null_mut();
        self.title_font = std::ptr::null_mut();
        self.images = 0;
        self.icon = std::ptr::null_mut();
    }

    fn create_children(&mut self) {
        let hwnd = self.hwnd;
        let child = |class: *const u16, text: &str, style: u32, id: i32| unsafe {
            let text = wide(text);
            CreateWindowExW(
                0,
                class,
                text.as_ptr(),
                WS_CHILD | WS_VISIBLE | style,
                0,
                0,
                0,
                0,
                hwnd,
                id as usize as _,
                instance(),
                std::ptr::null(),
            )
        };
        let static_class = wide("STATIC");
        let button_class = wide("BUTTON");
        self.title_label = child(
            static_class.as_ptr(),
            &self.title,
            SS_LEFT | SS_NOPREFIX,
            -1,
        );
        self.subtitle_label = child(
            static_class.as_ptr(),
            &self.subtitle,
            SS_LEFT | SS_NOPREFIX,
            -1,
        );
        self.list = child(
            WC_LISTVIEWW,
            "",
            // SHAREIMAGELISTS: the image lists belong to State, which replaces them when the
            // DPI changes and destroys them at the end.
            // OWNERDRAWFIXED: each row is drawn here, the outcome under the step on a line of
            // its own (see `draw_row`), so a long outcome has the full width.
            LVS_REPORT
                | LVS_NOCOLUMNHEADER
                | LVS_SINGLESEL
                | LVS_SHAREIMAGELISTS
                | LVS_OWNERDRAWFIXED
                | WS_TABSTOP,
            -1,
        );
        send(
            self.list,
            LVM_SETEXTENDEDLISTVIEWSTYLE,
            0,
            (LVS_EX_DOUBLEBUFFER | LVS_EX_FULLROWSELECT) as isize,
        );
        for i in 0..2 {
            let mut column: LVCOLUMNW = unsafe { std::mem::zeroed() };
            column.mask = LVCF_WIDTH;
            column.cx = 100;
            send(
                self.list,
                LVM_INSERTCOLUMNW,
                i,
                &column as *const _ as isize,
            );
        }
        self.progress = child(PROGRESS_CLASSW, "", PBS_MARQUEE, -1);
        send(self.progress, PBM_SETMARQUEE, 1, 0);
        if !self.running {
            unsafe { ShowWindow(self.progress, 0) };
        }

        // A folder (the status page's: the run log, its monthly archives and the setup log)
        // or the one log file a setup or uninstall writes.
        let log_label = if self.log.as_ref().is_some_and(|l| l.is_dir()) {
            "Open logs folder"
        } else {
            "Open log"
        };
        let mut buttons = vec![(ID_LOG, log_label)];
        for action in &self.actions {
            buttons.push(match action {
                Action::Update => (ID_UPDATE, "Update"),
                Action::Uninstall => (ID_UNINSTALL, "Uninstall"),
            });
        }
        buttons.push((IDOK, "Close"));
        for (id, text) in buttons {
            let style = WS_TABSTOP
                | if id == IDOK {
                    BS_DEFPUSHBUTTON
                } else {
                    BS_PUSHBUTTON
                } as u32;
            let button = child(button_class.as_ptr(), text, style, id);
            if matches!(id, ID_UPDATE | ID_UNINSTALL) {
                send(button, BCM_SETSHIELD, 0, 1);
            }
            self.buttons.push((id, button));
        }
        if self.log.is_none() {
            self.enable(ID_LOG, false);
        }
        self.enable(IDOK, !self.running);
        self.load_resources();
        let rows: Vec<(i32, String, String)> = self
            .rows
            .iter()
            .map(|r| (r.image, r.label.clone(), r.value.clone()))
            .collect();
        for (image, label, value) in rows {
            self.insert_row(image, &label, &value);
        }
    }

    fn button(&self, id: i32) -> HWND {
        self.buttons
            .iter()
            .find(|b| b.0 == id)
            .map_or(std::ptr::null_mut(), |b| b.1)
    }

    fn enable(&self, id: i32, on: bool) {
        let button = self.button(id);
        if !button.is_null() {
            unsafe { EnableWindow(button, if on { TRUE } else { FALSE }) };
        }
    }

    /// Positions everything for the current client size and DPI.
    fn layout(&mut self) {
        let mut client: RECT = unsafe { std::mem::zeroed() };
        unsafe { GetClientRect(self.hwnd, &mut client) };
        let (w, h) = (client.right, client.bottom);
        let m = self.px(MARGIN);
        let icon = self.px(HEADER_ICON);
        let text_x = m + icon + self.px(GAP);
        let text_w = w - text_x - m;
        let title_h = self.text_height(self.title_font, &self.title, text_w);
        let subtitle_h = self.text_height(self.font, &self.subtitle, text_w);
        let header_h = icon.max(title_h + self.px(4) + subtitle_h);
        let footer = self.px(FOOTER);
        let list_y = m + header_h + self.px(GAP);
        let bar_h = self.px(4);
        let list_h = h - footer - list_y - m - bar_h - self.px(6);
        unsafe {
            let place = |hwnd: HWND, x: i32, y: i32, cx: i32, cy: i32| {
                SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    x,
                    y,
                    cx,
                    cy,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            };
            place(self.title_label, text_x, m, text_w, title_h);
            place(
                self.subtitle_label,
                text_x,
                m + title_h + self.px(4),
                text_w,
                subtitle_h,
            );
            place(self.list, m, list_y, w - 2 * m, list_h);
            place(
                self.progress,
                m,
                list_y + list_h + self.px(6),
                w - 2 * m,
                bar_h,
            );

            // Buttons on the footer band: "Open log" on the left, the rest on the right.
            let bh = self.px(BUTTON_HEIGHT);
            let by = h - footer + (footer - bh) / 2;
            let mut right = w - m;
            for &(id, button) in self.buttons.iter().rev() {
                let bw = self.button_width(button, id);
                if id == ID_LOG {
                    place(button, m, by, bw, bh);
                } else {
                    place(button, right - bw, by, bw, bh);
                    right -= bw + self.px(8);
                }
            }
        }
        self.size_columns();
        unsafe { InvalidateRect(self.hwnd, std::ptr::null(), TRUE) };
    }

    fn button_width(&self, button: HWND, id: i32) -> i32 {
        let mut text = [0u16; 64];
        let n = unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::GetWindowTextW(
                button,
                text.as_mut_ptr(),
                text.len() as i32,
            )
        };
        let label = String::from_utf16_lossy(&text[..n.max(0) as usize]);
        let shield = if matches!(id, ID_UPDATE | ID_UNINSTALL) {
            self.px(20)
        } else {
            0
        };
        let width = self.text_width(self.font, &label) + self.px(28) + shield;
        width.max(self.px(BUTTON_MIN))
    }

    fn text_height(&self, font: HFONT, text: &str, width: i32) -> i32 {
        self.measure(font, text, width, DT_WORDBREAK).1
    }

    fn text_width(&self, font: HFONT, text: &str) -> i32 {
        self.measure(font, text, 10_000, DT_SINGLELINE).0
    }

    fn measure(&self, font: HFONT, text: &str, width: i32, flags: u32) -> (i32, i32) {
        if text.is_empty() {
            return (0, 0);
        }
        unsafe {
            let dc: HDC = GetDC(self.hwnd);
            let old = SelectObject(dc, font);
            let mut rect = RECT {
                left: 0,
                top: 0,
                right: width,
                bottom: 0,
            };
            let text = wide(text);
            DrawTextW(
                dc,
                text.as_ptr(),
                -1,
                &mut rect,
                flags | DT_CALCRECT | DT_NOPREFIX,
            );
            SelectObject(dc, old);
            ReleaseDC(self.hwnd, dc);
            (rect.right, rect.bottom)
        }
    }

    /// One column as wide as the list: `draw_row` lays out the step and its outcome inside
    /// it. The second column only holds the outcome text (for screen readers too).
    fn size_columns(&self) {
        let mut client: RECT = unsafe { std::mem::zeroed() };
        unsafe { GetClientRect(self.list, &mut client) };
        send(self.list, LVM_SETCOLUMNWIDTH, 0, client.right as isize);
        send(self.list, LVM_SETCOLUMNWIDTH, 1, 0);
    }

    fn line_height(&self) -> i32 {
        self.measure(self.font, "Ag", 1_000, DT_SINGLELINE)
            .1
            .max(self.px(14))
    }

    /// Room for the step and its outcome, one line each.
    fn row_height(&self) -> i32 {
        2 * self.line_height() + self.px(14)
    }

    /// A row's icon and the text of one of its columns.
    fn item(&self, index: usize, column: i32) -> (i32, String) {
        let mut text = [0u16; 1024];
        let mut item: LVITEMW = unsafe { std::mem::zeroed() };
        item.mask = LVIF_TEXT | if column == 0 { LVIF_IMAGE } else { 0 };
        item.iItem = index as i32;
        item.iSubItem = column;
        item.pszText = text.as_mut_ptr();
        item.cchTextMax = text.len() as i32;
        send(self.list, LVM_GETITEMW, 0, &mut item as *mut _ as isize);
        let n = text.iter().position(|&c| c == 0).unwrap_or(text.len());
        (item.iImage, String::from_utf16_lossy(&text[..n]))
    }

    /// The icon, the step on the first line and its outcome in grey on the second; a step
    /// with no outcome yet is centred on the icon.
    fn draw_row(&self, d: &DRAWITEMSTRUCT) {
        let (image, label) = self.item(d.itemID as usize, 0);
        let (_, outcome) = self.item(d.itemID as usize, 1);
        let r = d.rcItem;
        let (pad, line) = (self.px(6), self.line_height());
        let height = r.bottom - r.top;
        unsafe {
            let dc = d.hDC;
            FillRect(dc, &r, GetSysColorBrush(COLOR_WINDOW));
            let icon_y = r.top + (height - self.image_px) / 2;
            ImageList_Draw(
                self.images,
                image,
                dc,
                r.left + pad,
                icon_y,
                ILD_TRANSPARENT,
            );
            let old = SelectObject(dc, self.font);
            SetBkColor(dc, GetSysColor(COLOR_WINDOW));
            let left = r.left + pad + self.image_px + self.px(10);
            let mut text_top = r.top + (height - line) / 2;
            if !outcome.is_empty() {
                text_top = r.top + (height - 2 * line - self.px(2)) / 2;
            }
            let flags = DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS;
            let mut rect = RECT {
                left,
                top: text_top,
                right: r.right - pad,
                bottom: text_top + line,
            };
            SetTextColor(dc, GetSysColor(COLOR_WINDOWTEXT));
            let label = wide(&label);
            DrawTextW(dc, label.as_ptr(), -1, &mut rect, flags);
            if !outcome.is_empty() {
                rect.top += line + self.px(2);
                rect.bottom = rect.top + line;
                SetTextColor(dc, GetSysColor(COLOR_GRAYTEXT));
                let outcome = wide(&outcome);
                DrawTextW(dc, outcome.as_ptr(), -1, &mut rect, flags);
            }
            SelectObject(dc, old);
        }
    }

    fn insert_row(&mut self, image: i32, label: &str, value: &str) -> usize {
        let index = send(self.list, LVM_GETITEMCOUNT, 0, 0) as usize;
        let mut text = wide(label);
        let mut item: LVITEMW = unsafe { std::mem::zeroed() };
        item.mask = LVIF_TEXT | LVIF_IMAGE;
        item.iItem = index as i32;
        item.iImage = image;
        item.pszText = text.as_mut_ptr();
        send(self.list, LVM_INSERTITEMW, 0, &item as *const _ as isize);
        self.set_value(index, value);
        index
    }

    fn set_row(&self, index: usize, image: i32, label: &str) {
        let mut text = wide(label);
        let mut item: LVITEMW = unsafe { std::mem::zeroed() };
        item.mask = LVIF_TEXT | LVIF_IMAGE;
        item.iItem = index as i32;
        item.iImage = image;
        item.pszText = text.as_mut_ptr();
        send(self.list, LVM_SETITEMW, 0, &item as *const _ as isize);
    }

    fn set_value(&self, index: usize, value: &str) {
        let mut text = wide(value);
        let mut item: LVITEMW = unsafe { std::mem::zeroed() };
        item.iSubItem = 1;
        item.pszText = text.as_mut_ptr();
        send(
            self.list,
            LVM_SETITEMTEXTW,
            index,
            &item as *const _ as isize,
        );
    }

    fn set_texts(&mut self) {
        unsafe {
            let (title, subtitle) = (wide(&self.title), wide(&self.subtitle));
            SetWindowTextW(self.title_label, title.as_ptr());
            SetWindowTextW(self.subtitle_label, subtitle.as_ptr());
        }
        self.layout();
    }

    /// Applies what the worker has reported so far.
    fn drain(&mut self) {
        let events: Vec<Event> = match &self.rx {
            Some(rx) => rx.try_iter().collect(),
            None => return,
        };
        for event in events {
            match event {
                Event::Begin(label) => {
                    self.steps.push(Step {
                        label: label.clone(),
                        mark: None,
                    });
                    let index = self.insert_row(IMG_SYNC_REFRESH, &label, "");
                    // Steps arrive while the window is shown: keep the newest in view.
                    send(self.list, LVM_ENSUREVISIBLE, index, FALSE as isize);
                    self.size_columns();
                }
                Event::Progress(text) => {
                    if let Some(i) = self.open_step() {
                        self.set_row(i, IMG_SYNC_REFRESH, &text);
                        self.size_columns();
                    }
                }
                Event::End(mark, outcome) => {
                    if let Some(i) = self.open_step() {
                        self.steps[i].mark = Some(mark);
                        self.set_row(i, mark.image(), &self.steps[i].label);
                        self.set_value(i, &outcome);
                    }
                    self.size_columns();
                }
                Event::Say(text) => {
                    self.says.push(text);
                    self.subtitle = self.says.join("\n");
                    self.set_texts();
                }
                Event::Finished(mark, headline) => {
                    // A step cut short (by a panic) shows as failed, not as still running.
                    if let Some(i) = self.open_step() {
                        self.steps[i].mark = Some(Mark::Failed);
                        self.set_row(i, Mark::Failed.image(), &self.steps[i].label);
                        self.set_value(i, "stopped");
                    }
                    self.running = false;
                    self.finished = Some(mark);
                    self.title = headline;
                    self.header_icon = mark.icon();
                    self.load_header_icon();
                    self.set_texts();
                    unsafe {
                        ShowWindow(self.progress, 0);
                        EnableMenuItem(
                            GetSystemMenu(self.hwnd, FALSE),
                            SC_CLOSE,
                            MF_BYCOMMAND | MF_ENABLED,
                        );
                    }
                    self.enable(IDOK, true);
                    unsafe { SetFocus(self.button(IDOK)) };
                    // The steps took a while; the window may be behind others by now.
                    unsafe { SetForegroundWindow(self.hwnd) };
                }
            }
        }
    }

    fn open_step(&self) -> Option<usize> {
        self.steps.iter().rposition(|s| s.mark.is_none())
    }

    fn paint(&self, dc: HDC) {
        let mut client: RECT = unsafe { std::mem::zeroed() };
        unsafe {
            GetClientRect(self.hwnd, &mut client);
            FillRect(dc, &client, GetSysColorBrush(COLOR_WINDOW));
            let mut band = client;
            band.top = client.bottom - self.px(FOOTER);
            FillRect(dc, &band, GetSysColorBrush(COLOR_3DFACE));
            let m = self.px(MARGIN);
            let size = self.px(HEADER_ICON);
            if !self.icon.is_null() {
                DrawIconEx(
                    dc,
                    m,
                    m,
                    self.icon,
                    size,
                    size,
                    0,
                    std::ptr::null_mut(),
                    DI_NORMAL,
                );
            }
        }
    }

    /// A file with Notepad from System32, a folder with Explorer, each by full path. Not
    /// through the file or folder association: the setup window runs elevated, and those
    /// associations are the user's to change, so any program running as the user could
    /// otherwise be started with administrator rights.
    fn open_log(&self) {
        if let Some(log) = &self.log {
            let system = super::os::system_dir();
            let program = if log.is_dir() {
                // explorer.exe lives in the Windows directory, System32's parent.
                system.parent().unwrap_or(&system).join("explorer.exe")
            } else {
                system.join("notepad.exe")
            };
            let (verb, file) = (wide("open"), wide(&program));
            let params = wide(super::os::quote_arg(&log.to_string_lossy()));
            unsafe {
                ShellExecuteW(
                    self.hwnd,
                    verb.as_ptr(),
                    file.as_ptr(),
                    params.as_ptr(),
                    std::ptr::null(),
                    SW_SHOWNORMAL,
                )
            };
        }
    }

    /// Update or Uninstall: an elevated copy of this program takes over in its own window.
    fn hand_over(&mut self, action: Action) {
        let verb = match action {
            Action::Update => "install",
            Action::Uninstall => "uninstall",
        };
        let mut args = vec![verb.to_string(), super::WINDOW_FLAG.to_string()];
        if matches!(action, Action::Update) {
            // The servers and interval chosen at install stay (see `setup::kept_settings`).
            args.push("--keep-settings".to_string());
        }
        match super::os::relaunch_elevated(&args, false) {
            Ok(_) => unsafe {
                DestroyWindow(self.hwnd);
            },
            Err(e) => {
                let what = match action {
                    Action::Update => "Update",
                    Action::Uninstall => "Uninstall",
                };
                self.subtitle = format!("{what} did not run: {e}.");
                self.set_texts();
            }
        }
    }
}

impl Drop for State {
    fn drop(&mut self) {
        self.free_resources();
    }
}

fn send(hwnd: HWND, msg: u32, wparam: usize, lparam: isize) -> isize {
    unsafe { windows_sys::Win32::UI::WindowsAndMessaging::SendMessageW(hwnd, msg, wparam, lparam) }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        if msg == WM_NCCREATE {
            let create = lparam as *const CREATESTRUCTW;
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, (*create).lpCreateParams as isize);
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State;
        if state.is_null() {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let s = &mut *state;
        match msg {
            WM_CREATE => {
                s.hwnd = hwnd;
                s.dpi = GetDpiForWindow(hwnd).max(96);
                s.create_children();
                if s.running {
                    EnableMenuItem(
                        GetSystemMenu(hwnd, FALSE),
                        SC_CLOSE,
                        MF_BYCOMMAND | MF_GRAYED,
                    );
                }
                0
            }
            WM_ERASEBKGND => 1,
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = std::mem::zeroed();
                let dc = BeginPaint(hwnd, &mut ps);
                s.paint(dc);
                EndPaint(hwnd, &ps);
                0
            }
            // Themed buttons draw the window behind their rounded corners through this.
            WM_PRINTCLIENT => {
                s.paint(wparam as HDC);
                0
            }
            WM_CTLCOLORSTATIC => {
                let dc = wparam as HDC;
                SetTextColor(dc, GetSysColor(COLOR_WINDOWTEXT));
                SetBkColor(dc, GetSysColor(COLOR_WINDOW));
                GetSysColorBrush(COLOR_WINDOW) as LRESULT
            }
            WM_CTLCOLORBTN => GetSysColorBrush(COLOR_3DFACE) as LRESULT,
            // The list's rows (LVS_OWNERDRAWFIXED). The list asks for the height again when its
            // font changes, which `load_resources` does on a DPI change.
            WM_MEASUREITEM => {
                let m = &mut *(lparam as *mut MEASUREITEMSTRUCT);
                if m.CtlType == ODT_LISTVIEW {
                    m.itemHeight = s.row_height() as u32;
                }
                1
            }
            WM_DRAWITEM => {
                let d = &*(lparam as *const DRAWITEMSTRUCT);
                if d.CtlType == ODT_LISTVIEW {
                    s.draw_row(d);
                }
                1
            }
            WM_COMMAND => {
                match (wparam & 0xFFFF) as i32 {
                    IDOK | IDCANCEL if !s.running => {
                        DestroyWindow(hwnd);
                    }
                    ID_LOG => s.open_log(),
                    ID_UPDATE => s.hand_over(Action::Update),
                    ID_UNINSTALL => s.hand_over(Action::Uninstall),
                    _ => {}
                }
                0
            }
            WM_CLOSE => {
                // Ignored while steps run: see the module comment.
                if !s.running {
                    DestroyWindow(hwnd);
                }
                0
            }
            WM_EVENTS => {
                s.drain();
                0
            }
            WM_DPICHANGED => {
                s.dpi = ((wparam >> 16) & 0xFFFF) as u32;
                s.load_resources();
                let r = &*(lparam as *const RECT);
                SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                s.layout();
                0
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

/// Shows `page` until it is closed, running `work` (if any) on a worker thread meanwhile.
/// Returns the process exit code: 1 when the work finished with a failure.
pub fn run(page: Page, log: Option<PathBuf>, work: Option<Work>) -> i32 {
    unsafe {
        let controls = INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_LISTVIEW_CLASSES | ICC_PROGRESS_CLASS | ICC_STANDARD_CLASSES,
        };
        InitCommonControlsEx(&controls);
    }
    let (title, subtitle, rows, actions) = match page {
        Page::Steps { title, subtitle } => (title, subtitle, vec![], vec![]),
        Page::Status {
            title,
            subtitle,
            rows,
            actions,
        } => (title, subtitle, rows, actions),
    };
    let (tx, rx) = channel();
    let mut state = Box::new(State {
        hwnd: std::ptr::null_mut(),
        dpi: 96,
        title: title.clone(),
        subtitle,
        header_icon: IDI_APP_LOGO,
        running: work.is_some(),
        finished: None,
        says: vec![],
        steps: vec![],
        rows,
        actions,
        rx: Some(rx),
        log,
        title_label: std::ptr::null_mut(),
        subtitle_label: std::ptr::null_mut(),
        list: std::ptr::null_mut(),
        progress: std::ptr::null_mut(),
        buttons: vec![],
        font: std::ptr::null_mut(),
        title_font: std::ptr::null_mut(),
        images: 0,
        image_px: 20,
        icon: std::ptr::null_mut(),
    });

    let class = wide("nts-time-window");
    let caption = wide("nts-time");
    let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
    let hwnd = unsafe {
        let mut big: HICON = std::ptr::null_mut();
        let mut small: HICON = std::ptr::null_mut();
        LoadIconWithScaleDown(instance(), resource(IDI_APP_LOGO), 32, 32, &mut big);
        LoadIconWithScaleDown(instance(), resource(IDI_APP_LOGO), 16, 16, &mut small);
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(window_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance(),
            hIcon: big,
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class.as_ptr(),
            hIconSm: small,
        };
        RegisterClassExW(&wc);
        CreateWindowExW(
            0,
            class.as_ptr(),
            caption.as_ptr(),
            style,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            WIDTH,
            HEIGHT,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance(),
            &mut *state as *mut State as *const _,
        )
    };
    if hwnd.is_null() {
        message(
            &format!(
                "nts-time could not open its window: {}",
                std::io::Error::last_os_error()
            ),
            true,
        );
        return 1;
    }
    // The client area is sized for the DPI of the monitor the window opened on, then
    // centred on that monitor's work area.
    unsafe {
        let dpi = GetDpiForWindow(hwnd).max(96) as i32;
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: WIDTH * dpi / 96,
            bottom: HEIGHT * dpi / 96,
        };
        AdjustWindowRectExForDpi(&mut rect, style, FALSE, 0, dpi as u32);
        let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut info);
        let work_area = info.rcWork;
        let x = work_area.left + (work_area.right - work_area.left - w) / 2;
        let y = work_area.top + (work_area.bottom - work_area.top - h) / 2;
        SetWindowPos(hwnd, std::ptr::null_mut(), x, y, w, h, SWP_NOZORDER);
        state.layout();
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
        SetFocus(state.button(IDOK));
    }

    // The window can be closed only once `Finished` arrives, so it is sent here whatever
    // happens to the steps, a panic included.
    let worker = work.map(|work| {
        let sink = Sink {
            tx,
            hwnd: hwnd as usize,
        };
        std::thread::spawn(move || {
            let steps = sink.clone();
            let (mark, headline) =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(steps)))
                    .unwrap_or_else(|_| {
                        sink.send(Event::Say(
                            "nts-time stopped unexpectedly. The log has the steps it took.".into(),
                        ));
                        (Mark::Failed, "Something went wrong".into())
                    });
            sink.send(Event::Finished(mark, headline));
        })
    });

    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            if IsDialogMessageW(hwnd, &msg) == FALSE {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
    if let Some(worker) = worker {
        let _ = worker.join();
    }
    match state.finished {
        Some(Mark::Failed) => 1,
        _ => 0,
    }
}

/// Test builds only: shows each page with made-up steps, for looking at the window without
/// installing anything (`nts-time --window-preview install|failed|panic|uninstall|status`).
#[cfg(feature = "fault-injection")]
pub fn preview(which: &str) -> i32 {
    use std::time::Duration;
    let pause = || std::thread::sleep(Duration::from_millis(700));
    let steps: &[(&str, Mark, &str)] = &[
        ("Backing up Windows time settings", Mark::Done, "done"),
        ("Copying nts-time to Program Files", Mark::Done, "done"),
        ("Adding nts-time to Settings > Apps", Mark::Done, "done"),
        (
            "Scheduling nts-time to run at startup and every 15 minutes",
            Mark::Done,
            "done",
        ),
        ("Turning off Windows time sync", Mark::Done, "done"),
    ];
    let log = Some(PathBuf::from(r"C:\ProgramData\nts-time\install.log"));
    match which {
        "status" => run(
            Page::Status {
                title: "nts-time is keeping this PC's clock in step with the time servers".into(),
                subtitle: "It checks the time with authenticated time servers (NTS) at startup and every 15 minutes.".into(),
                rows: vec![
                    Row {
                        image: IMG_STATUS_SUCCESS,
                        label: "Last sync".into(),
                        value: "4 minutes ago: clock corrected by 0.9 ms, gradually over 2 s".into(),
                    },
                    Row {
                        image: IMG_NTS_SERVERS,
                        label: "Time servers".into(),
                        value: "8 of 8 agree, to within ±2.4 ms".into(),
                    },
                    Row {
                        image: IMG_APP_LOGO,
                        label: "Installed version".into(),
                        value: "0.1.0".into(),
                    },
                    Row {
                        image: IMG_STATUS_INFO,
                        label: "This download".into(),
                        value: "version 0.2.0: Update installs it".into(),
                    },
                ],
                actions: vec![Action::Update, Action::Uninstall],
            },
            // As the installed status window does: the folder of logs.
            Some(PathBuf::from(r"C:\ProgramData\nts-time")),
            None,
        ),
        "uninstall" => run(
            Page::Steps {
                title: "Uninstalling nts-time".into(),
                subtitle: "Windows' own time settings are put back first.".into(),
            },
            log,
            Some(Box::new(move |sink: Sink| {
                for (label, mark, outcome) in [
                    ("Restoring Windows time settings", Mark::Done, "done"),
                    ("Removing the scheduled task", Mark::Done, "done"),
                    ("Removing nts-time from Settings > Apps", Mark::Done, "done"),
                    (
                        "Restarting Windows Time and syncing the clock",
                        Mark::Warning,
                        "not done (W32Time did not change state within 60 s); the settings are restored",
                    ),
                    (
                        "Removing the program",
                        Mark::Done,
                        r"done; kept C:\Program Files\nts-time because it holds other files",
                    ),
                ] {
                    sink.send(Event::Begin(label.into()));
                    pause();
                    sink.send(Event::End(mark, outcome.into()));
                }
                sink.send(Event::Say(
                    "nts-time is uninstalled and Windows' time settings are back, but Windows Time did not start, so nothing keeps the clock in sync yet. Start the Windows Time service, or restart the PC.".into(),
                ));
                (Mark::Done, "nts-time is uninstalled".into())
            })),
        ),
        _ => {
            let (failed, panics) = (which == "failed", which == "panic");
            run(
                Page::Steps {
                    title: format!("Installing nts-time {}", env!("CARGO_PKG_VERSION")),
                    subtitle: "The time servers are checked first; nothing is changed unless they agree.".into(),
                },
                log,
                Some(Box::new(move |sink: Sink| {
                    sink.send(Event::Begin("Checking time servers".into()));
                    for i in 0..=8 {
                        sink.send(Event::Progress(format!("Checking time servers ({i} of 8)")));
                        std::thread::sleep(Duration::from_millis(250));
                    }
                    sink.send(Event::End(
                        Mark::Done,
                        "8 of 8 agree; this PC's clock is 1.7 ms ahead (±2.4 ms)".into(),
                    ));
                    // A bug in a step: the window must still become closable.
                    assert!(!panics, "a step panicked (preview)");
                    for (label, mark, outcome) in steps {
                        sink.send(Event::Begin((*label).into()));
                        pause();
                        sink.send(Event::End(*mark, (*outcome).into()));
                    }
                    sink.send(Event::Begin("Running the first sync".into()));
                    sink.send(Event::Progress(
                        "Running the first sync (this can take a few minutes)".into(),
                    ));
                    std::thread::sleep(Duration::from_secs(2));
                    if failed {
                        sink.send(Event::End(Mark::Failed, "failed".into()));
                        sink.send(Event::Begin("Turning Windows time sync back on".into()));
                        pause();
                        sink.send(Event::End(Mark::Done, "done".into()));
                        sink.send(Event::Say("The scheduled task could not run nts-time (result 0x80070002). Windows time sync was turned back on with your original settings; uninstall nts-time from Settings > Apps to remove the rest.".into()));
                        (Mark::Failed, "Setup stopped".into())
                    } else {
                        sink.send(Event::End(
                            Mark::Done,
                            "clock corrected by 1.8 ms, gradually over 4 s".into(),
                        ));
                        sink.send(Event::Say(
                            "nts-time is installed and keeps this PC's clock in step with the time servers.".into(),
                        ));
                        sink.send(Event::Say(
                            "To uninstall: find nts-time in Settings > Apps, then choose Uninstall."
                                .into(),
                        ));
                        (Mark::Done, "nts-time is installed".into())
                    }
                })),
            )
        }
    }
}
