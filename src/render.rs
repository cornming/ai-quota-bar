//! 把工作列上的內容畫成預乘 alpha 的 BGRA 像素，交給 UpdateLayeredWindow。
//!
//! 風格：深色 HUD 面板（不管工作列深淺色都一樣），霓虹青色邊框與四角括號、
//! 淡掃描線、LED 分段進度條（亮起的格子有光暈）、等寬數字。
//!
//! GDI 畫字不帶 alpha，所以先在黑底畫白字當遮罩，用亮度當覆蓋率再上色。

use crate::http::wide;
use crate::model::{level, Level};
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::{RECT, SIZE};
use windows_sys::Win32::Graphics::Gdi::*;

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Rgb(pub f32, pub f32, pub f32);

const fn hex(v: u32) -> Rgb {
    Rgb(((v >> 16) & 255) as f32 / 255.0, ((v >> 8) & 255) as f32 / 255.0, (v & 255) as f32 / 255.0)
}

// ---------- 配色 ----------

const PANEL: Rgb = hex(0x070B12);
const PANEL_TOP: Rgb = hex(0x0E1722);
const NEON: Rgb = hex(0x00E5FF);
const WARN: Rgb = hex(0xFFB020);
const CRIT: Rgb = hex(0xFF2E63);
const NAME: Rgb = hex(0xBDF6FF);
const LABEL: Rgb = hex(0xA6D4E4);
const VALUE: Rgb = hex(0xFFFFFF);
const SEG_OFF: Rgb = hex(0x1C3A48);
const IDLE: Rgb = hex(0x76858D);
/// LED 進度條的格數。
const SEGMENTS: i32 = 8;

/// 面板配色。深色是霓虹 HUD；淺色是白底、顏色加深以保持對比。
pub struct Theme {
    panel: Rgb,
    panel_top: Rgb,
    panel_alpha: f32,
    accent: Rgb,
    warn: Rgb,
    crit: Rgb,
    name: Rgb,
    label: Rgb,
    value: Rgb,
    seg_off: Rgb,
    idle: Rgb,
    scan_alpha: f32,
    border_alpha: (f32, f32),
    /// LED 與狀態燈的光暈；淺色面板上「加亮」只會變成白暈，所以是 0。
    glow_alpha: f32,
    /// 資料過期時內容的透明度。
    stale_alpha: f32,
    /// 文字覆蓋率的 gamma；淺底深字要更小（筆畫更實），否則看起來又細又糊。
    text_gamma: f32,
}

pub fn theme(light: bool) -> Theme {
    if light {
        Theme {
            // 面板比 Windows 淺色工作列（約 #EEF0F3）更白，才分得出來。
            panel: hex(0xF4F8FB),
            panel_top: hex(0xFFFFFF),
            panel_alpha: 1.0,
            accent: hex(0x0580AA),
            warn: hex(0xB85F00),
            crit: hex(0xCC1442),
            name: hex(0x0B3A4A),
            label: hex(0x1C3440),
            value: hex(0x000000),
            // 暗格要淡（接近底色），亮格才跳得出來；跟深色主題同樣的道理。
            seg_off: hex(0xD6E1E7),
            idle: hex(0x5C6C75),
            scan_alpha: 0.0,
            border_alpha: (0.55, 0.85),
            glow_alpha: 0.0,
            stale_alpha: 0.75,
            text_gamma: 0.5,
        }
    } else {
        Theme {
            panel: PANEL,
            panel_top: PANEL_TOP,
            panel_alpha: 1.0,
            accent: NEON,
            warn: WARN,
            crit: CRIT,
            name: NAME,
            label: LABEL,
            value: VALUE,
            seg_off: SEG_OFF,
            idle: IDLE,
            scan_alpha: 0.02,
            border_alpha: (0.22, 0.55),
            glow_alpha: 0.22,
            stale_alpha: 0.55,
            text_gamma: 0.7,
        }
    }
}

fn level_color(th: &Theme, used: f64) -> Rgb {
    match level(used) {
        Level::Normal => th.accent,
        Level::Warn => th.warn,
        Level::Crit => th.crit,
    }
}

// ---------- 資料 ----------

/// 一列：「5H ▮▮▮▯▯▯▯▯▯▯ 28%」。
#[derive(Clone, PartialEq, Debug)]
pub struct Row {
    pub label: String,
    pub used: Option<f64>,
}

/// 一家：狀態燈與名稱在左，最多兩列數值在右。
#[derive(Clone, PartialEq, Debug)]
pub struct Block {
    /// 有對應的 App 圖示就畫圖示，沒有才畫名稱文字。
    pub provider: Option<crate::providers::Provider>,
    pub name: String,
    pub rows: Vec<Row>,
    /// 資料過期（登入過期或暫時錯誤）時淡化顯示。
    pub stale: bool,
}

#[derive(Clone, PartialEq, Debug)]
pub struct Model {
    pub blocks: Vec<Block>,
    /// 工作列是深色。面板本身固定深色，淺色工作列時加一圈外框陰影讓面板浮起來。
    pub dark: bool,
    /// 面板用淺色主題。
    pub light: bool,
    pub hover: bool,
    /// 顯示剩餘百分比（進度條也改成剩下多少），顏色仍依已用程度。
    pub show_remaining: bool,
    /// 精簡模式（小螢幕自動縮減寬度：省略 LED 分段條並收緊間距）。
    pub compact: bool,
}

#[derive(Clone)]
pub struct Frame {
    pub w: i32,
    pub h: i32,
    pub px: Vec<[u8; 4]>,
}

// ---------- 畫布 ----------

struct Canvas {
    w: i32,
    h: i32,
    /// 未預乘的 RGBA（0–1），最後再轉換。
    px: Vec<[f32; 4]>,
}

impl Canvas {
    fn new(w: i32, h: i32) -> Self {
        Canvas { w, h, px: vec![[0.0; 4]; (w * h) as usize] }
    }

    fn blend(&mut self, x: i32, y: i32, c: Rgb, a: f32) {
        if x < 0 || y < 0 || x >= self.w || y >= self.h || a <= 0.0 {
            return;
        }
        let a = a.min(1.0);
        let p = &mut self.px[(y * self.w + x) as usize];
        let out_a = a + p[3] * (1.0 - a);
        if out_a <= 0.0 {
            return;
        }
        let mix = |src: f32, dst: f32| (src * a + dst * p[3] * (1.0 - a)) / out_a;
        *p = [mix(c.0, p[0]), mix(c.1, p[1]), mix(c.2, p[2]), out_a];
    }

    /// 只加亮不蓋掉（光暈用）。
    fn add(&mut self, x: i32, y: i32, c: Rgb, a: f32) {
        if x < 0 || y < 0 || x >= self.w || y >= self.h || a <= 0.0 {
            return;
        }
        let p = &mut self.px[(y * self.w + x) as usize];
        let base_a = p[3];
        let out_a = (base_a + a * (1.0 - base_a)).min(1.0);
        let k = a / out_a.max(1e-6);
        p[0] = (p[0] * base_a / out_a.max(1e-6) + c.0 * k).min(1.0);
        p[1] = (p[1] * base_a / out_a.max(1e-6) + c.1 * k).min(1.0);
        p[2] = (p[2] * base_a / out_a.max(1e-6) + c.2 * k).min(1.0);
        p[3] = out_a;
    }

    fn fill(&mut self, x: i32, y: i32, w: i32, h: i32, c: Rgb, a: f32) {
        for yy in y..y + h {
            for xx in x..x + w {
                self.blend(xx, yy, c, a);
            }
        }
    }

    /// 圓角矩形；`grad` 不為 None 時由上往下從 grad 漸變到 c。
    fn rrect(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, c: Rgb, a: f32, grad: Option<Rgb>) {
        for py in (y.floor() as i32)..((y + h).ceil() as i32) {
            for px in (x.floor() as i32)..((x + w).ceil() as i32) {
                let cov = rrect_coverage(px as f32 + 0.5, py as f32 + 0.5, x, y, w, h, r);
                if cov > 0.0 {
                    let col = match grad {
                        Some(top) => {
                            let t = ((py as f32 + 0.5 - y) / h).clamp(0.0, 1.0);
                            Rgb(top.0 + (c.0 - top.0) * t, top.1 + (c.1 - top.1) * t, top.2 + (c.2 - top.2) * t)
                        }
                        None => c,
                    };
                    self.blend(px, py, col, a * cov);
                }
            }
        }
    }

    /// 圓角矩形外框（寬 `t`）。
    fn rrect_stroke(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, t: f32, c: Rgb, a: f32) {
        for py in (y.floor() as i32 - 1)..((y + h).ceil() as i32 + 1) {
            for px in (x.floor() as i32 - 1)..((x + w).ceil() as i32 + 1) {
                let d = rrect_sdf(px as f32 + 0.5, py as f32 + 0.5, x, y, w, h, r);
                let cov = (t / 2.0 + 0.5 - (d + t / 2.0).abs()).clamp(0.0, 1.0);
                self.blend(px, py, c, a * cov);
            }
        }
    }

    /// 矩形周圍的柔和光暈。
    fn glow(&mut self, x: f32, y: f32, w: f32, h: f32, radius: f32, c: Rgb, a: f32) {
        for py in ((y - radius).floor() as i32)..((y + h + radius).ceil() as i32) {
            for px in ((x - radius).floor() as i32)..((x + w + radius).ceil() as i32) {
                let d = rrect_sdf(px as f32 + 0.5, py as f32 + 0.5, x, y, w, h, 0.0).max(0.0);
                if d < radius {
                    let f = 1.0 - d / radius;
                    self.add(px, py, c, a * f * f);
                }
            }
        }
    }

    fn circle(&mut self, cx: f32, cy: f32, r: f32, c: Rgb, a: f32) {
        for py in ((cy - r - 1.0).floor() as i32)..((cy + r + 1.0).ceil() as i32) {
            for px in ((cx - r - 1.0).floor() as i32)..((cx + r + 1.0).ceil() as i32) {
                let d = ((px as f32 + 0.5 - cx).powi(2) + (py as f32 + 0.5 - cy).powi(2)).sqrt();
                self.blend(px, py, c, a * (r + 0.5 - d).clamp(0.0, 1.0));
            }
        }
    }

    fn into_frame(self) -> Frame {
        self.finish(true)
    }

    fn into_frame_exact(self) -> Frame {
        self.finish(false)
    }

    fn finish(self, min_alpha: bool) -> Frame {
        let px = self
            .px
            .iter()
            .map(|p| {
                // 工作列小工具用最低 alpha 讓整塊都能點；獨立視窗保留真實透明度讓陰影外可穿透。
                let a = if min_alpha { p[3].max(1.0 / 255.0) } else { p[3].clamp(0.0, 1.0) };
                let q = |v: f32| (v * a * 255.0).round().clamp(0.0, 255.0) as u8;
                [q(p[2]), q(p[1]), q(p[0]), (a * 255.0).round() as u8]
            })
            .collect();
        Frame { w: self.w, h: self.h, px }
    }
}

/// 點到圓角矩形邊界的帶號距離（內部為負）。
fn rrect_sdf(px: f32, py: f32, x: f32, y: f32, w: f32, h: f32, r: f32) -> f32 {
    let (hw, hh) = (w / 2.0, h / 2.0);
    let (cx, cy) = (x + hw, y + hh);
    let qx = (px - cx).abs() - (hw - r);
    let qy = (py - cy).abs() - (hh - r);
    let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    outside + qx.max(qy).min(0.0) - r
}

fn rrect_coverage(px: f32, py: f32, x: f32, y: f32, w: f32, h: f32, r: f32) -> f32 {
    (0.5 - rrect_sdf(px, py, x, y, w, h, r)).clamp(0.0, 1.0)
}

// ---------- 文字 ----------

/// 用 GDI 量字與畫字，回傳覆蓋率遮罩。
struct TextMask {
    dc: HDC,
    font: HFONT,
    gamma: f32,
}

impl TextMask {
    unsafe fn new(px: i32, weight: i32, face: &str) -> Self {
        let dc = CreateCompatibleDC(null_mut());
        let face = wide(face);
        let font = CreateFontW(
            -px, 0, 0, 0, weight, 0, 0, 0,
            DEFAULT_CHARSET as u32, OUT_TT_PRECIS as u32, CLIP_DEFAULT_PRECIS as u32,
            ANTIALIASED_QUALITY as u32, (DEFAULT_PITCH | FF_DONTCARE) as u32, face.as_ptr(),
        );
        SelectObject(dc, font);
        TextMask { dc, font, gamma: 0.7 }
    }

    /// 依主題調整筆畫粗細（見 `Theme::text_gamma`）。
    fn gamma(mut self, g: f32) -> Self {
        self.gamma = g;
        self
    }

    unsafe fn measure(&self, s: &str) -> (i32, i32) {
        let w = wide(s);
        let mut sz = SIZE { cx: 0, cy: 0 };
        GetTextExtentPoint32W(self.dc, w.as_ptr(), (w.len() - 1) as i32, &mut sz);
        (sz.cx, sz.cy)
    }

    /// 字的上緣到基線的距離，用來讓不同字型的字對齊同一條基線。
    unsafe fn ascent(&self) -> i32 {
        let mut tm: TEXTMETRICW = std::mem::zeroed();
        GetTextMetricsW(self.dc, &mut tm);
        tm.tmAscent
    }

    /// 裁切超過 `max_w` 的文字並加上省略號「…」。
    unsafe fn fit_text(&self, s: &str, max_w: i32) -> String {
        if max_w <= 0 || self.measure(s).0 <= max_w {
            return s.to_string();
        }
        let ell_w = self.measure("…").0;
        let mut out = String::new();
        for ch in s.chars() {
            let mut next = out.clone();
            next.push(ch);
            if self.measure(&next).0 + ell_w > max_w {
                break;
            }
            out = next;
        }
        out.push('…');
        out
    }

    /// 在畫布上畫字，`baseline` 是基線的 y。
    unsafe fn draw(&self, cv: &mut Canvas, s: &str, x: i32, baseline: i32, c: Rgb, alpha: f32) {
        let (tw, th) = self.measure(s);
        if tw <= 0 || th <= 0 {
            return;
        }
        let y = baseline - self.ascent();
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: tw,
                biHeight: -th,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..std::mem::zeroed()
            },
            ..std::mem::zeroed()
        };
        let mut bits = null_mut();
        let bmp = CreateDIBSection(self.dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if bmp.is_null() {
            return;
        }
        let old = SelectObject(self.dc, bmp);
        SetBkMode(self.dc, TRANSPARENT as i32);
        SetTextColor(self.dc, 0x00FF_FFFF);
        let w = wide(s);
        let mut rc = RECT { left: 0, top: 0, right: tw, bottom: th };
        DrawTextW(self.dc, w.as_ptr(), (w.len() - 1) as i32, &mut rc, DT_SINGLELINE | DT_NOPREFIX | DT_LEFT | DT_TOP);
        GdiFlush();
        let data = std::slice::from_raw_parts(bits as *const [u8; 4], (tw * th) as usize);
        for yy in 0..th {
            for xx in 0..tw {
                let p = data[(yy * tw + xx) as usize];
                let cov = (p[0] as f32 + p[1] as f32 + p[2] as f32) / (3.0 * 255.0);
                // 小字的灰階反鋸齒邊緣偏淡，加一點 gamma 讓筆畫實一點。
                cv.blend(x + xx, y + yy, c, cov.powf(self.gamma) * alpha);
            }
        }
        SelectObject(self.dc, old);
        DeleteObject(bmp);
    }
}

impl Drop for TextMask {
    fn drop(&mut self) {
        unsafe {
            DeleteObject(self.font);
            DeleteDC(self.dc);
        }
    }
}

fn value_text(used: Option<f64>) -> String {
    match used {
        Some(v) => format!("{:>3}%", v.round().clamp(0.0, 999.0) as i64),
        None => "  –%".into(),
    }
}

/// 這家目前最嚴重的程度，決定狀態燈顏色。
fn block_color(th: &Theme, b: &Block) -> Rgb {
    if b.stale {
        return th.idle;
    }
    b.rows
        .iter()
        .filter_map(|r| r.used)
        .fold(None::<f64>, |m, u| Some(m.map_or(u, |m| m.max(u))))
        .map_or(th.idle, |u| level_color(th, u))
}

// ---------- 版面 ----------

/// 畫出整條。`h` 是工作列高度（實際像素），`scale` 是 DPI 倍率。
pub fn render(m: &Model, h: i32, scale: f32) -> Frame {
    let s = |v: f32| (v * scale).round() as i32;
    let f = |v: f32| v * scale;
    let th = theme(m.light);
    unsafe {
        let g = th.text_gamma;
        let name_font = TextMask::new(s(9.5), 600, "Bahnschrift").gamma(g);
        let hint_font = TextMask::new(s(11.5), 600, "Microsoft JhengHei UI").gamma(g);
        let label_font = TextMask::new(s(10.0), 600, "Cascadia Mono").gamma(g);
        let value_font = TextMask::new(s(11.0), 700, "Cascadia Mono").gamma(g);

        let pad_x = s(if m.compact { 5.0 } else { 8.0 });
        let dot_gap = s(4.0);
        let name_gap = s(if m.compact { 4.0 } else { 6.0 });
        let sep_gap = s(if m.compact { 3.0 } else { 5.0 });
        let seg_w = s(2.0).max(2);
        let seg_gap = s(1.0).max(1);
        let seg_h = s(6.0).max(3);
        let bar_w = if m.compact { 0 } else { SEGMENTS * seg_w + (SEGMENTS - 1) * seg_gap };
        let col_gap = s(if m.compact { 2.0 } else { 3.0 });
        let dot_r = f(2.5);

        let value_w = value_font.measure("100%").0;
        let icon_size = s(if m.compact { 15.0 } else { 18.0 }).min(h - s(12.0)).max(12);
        let dot_w = (dot_r * 2.0).ceil() as i32;
        struct Lay {
            icon: Option<std::rc::Rc<crate::icons::Icon>>,
            /// 圖示或「狀態燈＋名稱」的寬度。
            head_w: i32,
            label_w: i32,
            banner: bool,
        }
        let lays: Vec<Lay> = m
            .blocks
            .iter()
            .map(|b| {
                let banner = b.rows.is_empty();
                let icon = if banner { None } else { b.provider.and_then(|p| crate::icons::get(p, icon_size, m.light)) };
                let head_w = if icon.is_some() {
                    icon_size
                } else if banner {
                    dot_w + dot_gap + s(2.0) + hint_font.measure(&b.name).0
                } else {
                    dot_w + dot_gap + name_font.measure(&b.name).0
                };
                Lay {
                    head_w,
                    icon,
                    label_w: b.rows.iter().map(|r| label_font.measure(&r.label).0).max().unwrap_or(0),
                    banner,
                }
            })
            .collect();
        let block_w = |l: &Lay| {
            if l.banner {
                l.head_w
            } else if m.compact {
                l.head_w + name_gap + l.label_w + col_gap + value_w
            } else {
                l.head_w + name_gap + l.label_w + col_gap + bar_w + col_gap + value_w
            }
        };
        let content: i32 =
            lays.iter().map(block_w).sum::<i32>() + (sep_gap * 2 + 1) * (lays.len() as i32 - 1).max(0);
        let total = pad_x * 2 + content;
        let mut cv = Canvas::new(total.max(1), h.max(1));

        // 面板：上下各留一點，讓工作列看得出這是一塊浮起來的 HUD。
        let my = f(2.0);
        let (px0, py0, pw, ph) = (f(1.0), my, total as f32 - f(2.0), h as f32 - my * 2.0);
        let radius = f(5.0);
        if !m.dark {
            // 淺色工作列：外圈淡陰影。
            cv.rrect_stroke(px0, py0, pw, ph, radius, f(2.0), hex(0x000000), 0.14);
        }
        cv.rrect(px0, py0, pw, ph, radius, th.panel, th.panel_alpha, Some(th.panel_top));
        // 掃描線。
        let step = s(3.0).max(2);
        let mut yy = py0 as i32 + 1;
        while (yy as f32) < py0 + ph - 1.0 {
            for xx in (px0 as i32 + 2)..((px0 + pw) as i32 - 2) {
                cv.blend(xx, yy, th.accent, th.scan_alpha);
            }
            yy += step;
        }
        // 邊框與四角括號。
        cv.rrect_stroke(px0 + 0.5, py0 + 0.5, pw - 1.0, ph - 1.0, radius, 1.0, th.accent, if m.hover { th.border_alpha.1 } else { th.border_alpha.0 });
        let arm = s(7.0);
        let t = s(1.5).max(1);
        let (l, tp, r, b) = (px0 as i32, py0 as i32, (px0 + pw) as i32, (py0 + ph) as i32);
        let corner_a = if m.hover { 1.0 } else { 0.85 };
        for (cx, cy, dx, dy) in [(l, tp, 1, 1), (r, tp, -1, 1), (l, b, 1, -1), (r, b, -1, -1)] {
            let hx = if dx > 0 { cx } else { cx - arm };
            let vy = if dy > 0 { cy } else { cy - arm };
            let hy = if dy > 0 { cy } else { cy - t };
            let vx = if dx > 0 { cx } else { cx - t };
            cv.fill(hx, hy, arm, t, th.accent, corner_a);
            cv.fill(vx, vy, t, arm, th.accent, corner_a);
        }

        // 內容。
        let mid = h / 2;
        let value_asc = value_font.ascent();
        let row_pitch = s(14.5);
        let mut x = pad_x;
        for (i, (b, lay)) in m.blocks.iter().zip(&lays).enumerate() {
            if i > 0 {
                // 區塊分隔線：上下淡出。
                let sx = x + sep_gap;
                let (top, bot) = (py0 as i32 + s(6.0), (py0 + ph) as i32 - s(6.0));
                for yy in top..bot {
                    let t = (yy - top) as f32 / (bot - top).max(1) as f32;
                    let fade = 1.0 - (t * 2.0 - 1.0).abs();
                    cv.blend(sx, yy, th.accent, 0.35 * fade);
                }
                x += sep_gap * 2 + 1;
            }
            let a = if b.stale { th.stale_alpha } else { 1.0 };
            if lay.banner {
                // 尚未設定或初始檢查中的橫幅樣式：狀態燈＋中文提示，不畫空的進度條。
                let dc = if b.stale { th.idle } else { th.warn };
                let dcx = x as f32 + dot_r;
                let dcy = mid as f32;
                if !b.stale && !m.light {
                    cv.glow(dcx - dot_r, dcy - dot_r, dot_r * 2.0, dot_r * 2.0, f(4.0), dc, 0.40);
                }
                cv.circle(dcx, dcy, dot_r, dc, 1.0);
                let (_, th_px) = hint_font.measure("設定");
                let hint_base = mid - th_px / 2 + hint_font.ascent();
                let tc = if b.stale { th.label } else { th.value };
                hint_font.draw(&mut cv, &b.name, x + dot_w + dot_gap + s(2.0), hint_base, tc, a);
                x += block_w(lay);
                continue;
            }
            let dc = block_color(&th, b);
            if let Some(icon) = &lay.icon {
                // App 圖示；過期時轉灰階並淡化。右下角疊一顆狀態燈。
                let iy = mid - icon.size / 2;
                for yy in 0..icon.size {
                    for xx in 0..icon.size {
                        let p = icon.px[(yy * icon.size + xx) as usize];
                        let c = if b.stale {
                            let l = 0.2126 * p[0] + 0.7152 * p[1] + 0.0722 * p[2];
                            // 淺色面板上白色的圖示轉灰階後會跟底色混在一起，壓暗一點。
                            let l = if m.light { l * 0.62 } else { l };
                            Rgb(l, l, l)
                        } else {
                            Rgb(p[0], p[1], p[2])
                        };
                        cv.blend(x + xx, iy + yy, c, p[3] * a);
                    }
                }
                let lr = f(2.6);
                let (lx, ly) = ((x + icon.size) as f32 - lr * 0.4, (iy + icon.size) as f32 - lr * 0.4);
                cv.circle(lx, ly, lr + f(1.2), th.panel_top, 1.0);
                if !b.stale && !m.light {
                    cv.glow(lx - lr, ly - lr, lr * 2.0, lr * 2.0, f(4.0), dc, 0.35);
                }
                cv.circle(lx, ly, lr, dc, 1.0);
            } else {
                let dcx = x as f32 + dot_r;
                let dcy = mid as f32;
                if !b.stale && !m.light {
                    cv.glow(dcx - dot_r, dcy - dot_r, dot_r * 2.0, dot_r * 2.0, f(4.0), dc, 0.35);
                }
                cv.circle(dcx, dcy, dot_r, dc, 1.0);
                let name_base = mid + name_font.ascent() / 2 - s(1.0);
                name_font.draw(&mut cv, &b.name, x + dot_w + dot_gap, name_base, th.name, a);
            }

            let cx = x + lay.head_w + name_gap;
            let n = b.rows.len().max(1) as i32;
            let first_center = mid - row_pitch * (n - 1) / 2;
            for (ri, r) in b.rows.iter().enumerate() {
                let rc = first_center + row_pitch * ri as i32;
                let base = rc + value_asc / 2 - s(1.0);
                label_font.draw(&mut cv, &r.label, cx, base, th.label, a);
                let shown = r.used.map(|u| if m.show_remaining { 100.0 - u.clamp(0.0, 100.0) } else { u.clamp(0.0, 100.0) });
                let vt = value_text(shown);
                let vcol = match r.used {
                    Some(u) if level(u) != Level::Normal => level_color(&th, u),
                    _ => th.value,
                };
                let right_edge = if m.compact {
                    cx + lay.label_w + col_gap + value_w
                } else {
                    // LED 分段條。
                    let bx = cx + lay.label_w + col_gap;
                    let by = rc - seg_h / 2;
                    let lit = shown.map_or(0, |v| ((v / 100.0) * SEGMENTS as f64).ceil() as i32);
                    let color = r.used.map_or(th.idle, |u| level_color(&th, u));
                    for k in 0..SEGMENTS {
                        let sx = bx + k * (seg_w + seg_gap);
                        if k < lit {
                            if !b.stale && th.glow_alpha > 0.0 {
                                cv.glow(sx as f32, by as f32, seg_w as f32, seg_h as f32, f(3.0), color, th.glow_alpha);
                            }
                            cv.fill(sx, by, seg_w, seg_h, color, a);
                        } else {
                            cv.fill(sx, by, seg_w, seg_h, th.seg_off, a);
                        }
                    }
                    bx + bar_w + col_gap + value_w
                };
                let vx = right_edge - value_font.measure(&vt).0;
                value_font.draw(&mut cv, &vt, vx, base, vcol, a);
            }
            x += block_w(lay);
        }
        cv.into_frame()
    }
}

// ---------- 滑鼠提示 ----------

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum TipKind {
    /// 每家的標題，例如「Claude（pro）」。
    Header,
    /// 一個額度視窗；`used` 決定行首狀態燈的顏色。
    Body,
    /// 次要說明，例如「查詢中…」。
    Note,
    /// 錯誤或限流訊息。
    Warn,
    /// 最下面的操作說明。
    Footer,
}

#[derive(Clone, PartialEq, Debug)]
pub struct TipLine {
    pub kind: TipKind,
    pub text: String,
    pub used: Option<f64>,
}

/// 滑鼠提示卡片：和小工具同一套主題的 HUD 面板，外圍留一圈陰影。
/// 回傳畫面與卡片在畫面裡的偏移（陰影寬度），放視窗時要扣掉。
pub fn tooltip(lines: &[TipLine], scale: f32, light: bool) -> (Frame, i32) {
    let s = |v: f32| (v * scale).round() as i32;
    let f = |v: f32| v * scale;
    let th = theme(light);
    unsafe {
        let body = TextMask::new(s(13.0), 400, "Microsoft JhengHei UI").gamma(th.text_gamma);
        let head = TextMask::new(s(13.0), 700, "Microsoft JhengHei UI").gamma(th.text_gamma);
        // 標題用比主題色淡一點的青色，比較好讀。
        let head_c = if light { hex(0x07657F) } else { hex(0x8FE8FF) };
        let (pad_x, pad_y) = (s(14.0), s(10.0));
        let indent = s(16.0);
        let line_h = s(20.0);
        let section_gap = s(5.0);
        let footer_gap = s(9.0);
        let shadow = s(12.0);

        let mut card_w = 0;
        let mut card_h = pad_y * 2;
        for (i, l) in lines.iter().enumerate() {
            let w = match l.kind {
                TipKind::Header => head.measure(&l.text).0,
                TipKind::Footer => body.measure(&l.text).0,
                _ => indent + body.measure(&l.text).0,
            };
            card_w = card_w.max(w);
            card_h += line_h;
            if i > 0 && l.kind == TipKind::Header {
                card_h += section_gap;
            }
            if l.kind == TipKind::Footer {
                card_h += footer_gap;
            }
        }
        card_w += pad_x * 2;
        let (w, h) = (card_w + shadow * 2, card_h + shadow * 2);
        let mut cv = Canvas::new(w, h);
        let (x0, y0, cw, ch) = (shadow as f32, shadow as f32, card_w as f32, card_h as f32);
        let radius = f(7.0);

        // 陰影：往外一圈圈變淡，往下偏一點。
        let dy = f(3.0);
        let n = shadow.max(1);
        for k in 0..n {
            let e = k as f32;
            let a = 0.05 * (1.0 - e / n as f32).powi(2) * if light { 0.6 } else { 1.0 };
            cv.rrect(x0 - e, y0 - e + dy, cw + 2.0 * e, ch + 2.0 * e, radius + e, hex(0x000000), a, None);
        }
        cv.rrect(x0, y0, cw, ch, radius, th.panel, 0.98, Some(th.panel_top));
        cv.rrect_stroke(x0 + 0.5, y0 + 0.5, cw - 1.0, ch - 1.0, radius, 1.0, th.accent, th.border_alpha.1);
        // 四角括號，跟小工具一樣。
        let arm = s(8.0);
        let t = s(1.5).max(1);
        let (l, tp, r, b) = (x0 as i32, y0 as i32, (x0 + cw) as i32, (y0 + ch) as i32);
        for (cx, cy, dx, dy) in [(l, tp, 1, 1), (r, tp, -1, 1), (l, b, 1, -1), (r, b, -1, -1)] {
            let hx = if dx > 0 { cx } else { cx - arm };
            let vy = if dy > 0 { cy } else { cy - arm };
            let hy = if dy > 0 { cy } else { cy - t };
            let vx = if dx > 0 { cx } else { cx - t };
            cv.fill(hx, hy, arm, t, th.accent, 0.9);
            cv.fill(vx, vy, t, arm, th.accent, 0.9);
        }

        let asc = body.ascent();
        let (_, text_h) = body.measure("Ag");
        let x = shadow + pad_x;
        let mut y = shadow + pad_y;
        for (i, ln) in lines.iter().enumerate() {
            if i > 0 && ln.kind == TipKind::Header {
                y += section_gap;
            }
            if ln.kind == TipKind::Footer {
                y += footer_gap;
                let sy = y - footer_gap / 2;
                for xx in x..(shadow + card_w - pad_x) {
                    cv.blend(xx, sy, th.accent, 0.25);
                }
            }
            let base = y + (line_h - text_h) / 2 + asc;
            match ln.kind {
                TipKind::Header => head.draw(&mut cv, &ln.text, x, base, head_c, 1.0),
                TipKind::Footer => body.draw(&mut cv, &ln.text, x, base, th.label, 1.0),
                kind => {
                    if let Some(u) = ln.used {
                        let c = level_color(&th, u);
                        let (dx, dy, dr) = ((x + indent / 2 - s(2.0)) as f32, (y + line_h / 2) as f32, f(3.0));
                        if !light {
                            cv.glow(dx - dr, dy - dr, dr * 2.0, dr * 2.0, f(4.0), c, 0.35);
                        }
                        cv.circle(dx, dy, dr, c, 1.0);
                    }
                    let c = match kind {
                        TipKind::Warn => th.warn,
                        TipKind::Note => th.label,
                        _ => th.value,
                    };
                    body.draw(&mut cv, &ln.text, x + indent, base, c, if kind == TipKind::Body { 0.94 } else { 1.0 });
                }
            }
            y += line_h;
        }
        (cv.into_frame(), shadow)
    }
}

/// 更新時掃過的光澤：一道斜向的亮帶從左到右，`t` 是 0–1 的進度。
/// 只加亮已經畫出來的像素（依原本的透明度），所以光不會跑到面板外面。
/// 淺色面板上白光看不出來，改成一道淡淡的主題色光帶。
pub fn sheen(base: &Frame, t: f32, scale: f32, light: bool) -> Frame {
    // 光帶的顏色（BGR 順序，0–1）與強度。
    let (tint, strength) = if light { ([0.69, 0.56, 0.04], 0.55) } else { ([1.0, 1.0, 0.92], 1.0) };
    let mut out = base.clone();
    let band = 22.0 * scale; // 亮帶的半寬
    let skew = 0.8; // 每往下一個像素，亮帶往左偏多少
    let h = base.h as f32;
    let travel = base.w as f32 + band * 2.0 + skew * h;
    let center = -band + t * travel;
    for y in 0..base.h {
        let row_center = center - skew * (y as f32 - h / 2.0);
        let x0 = ((row_center - band).floor() as i32).max(0);
        let x1 = ((row_center + band).ceil() as i32).min(base.w);
        for x in x0..x1 {
            let d = (x as f32 + 0.5 - row_center) / band;
            if d.abs() >= 1.0 {
                continue;
            }
            // 柔和的外圈加上中間一道細的高光。
            let soft = (1.0 - d * d).powi(2) * 0.30;
            let core = (1.0 - (d * 6.0).abs()).max(0.0) * 0.35;
            let k = (soft + core) * strength;
            let p = &mut out.px[(y * base.w + x) as usize];
            let a = p[3] as f32;
            if a < 8.0 {
                continue;
            }
            // 預乘 alpha：顏色值不能超過 alpha。往白色（帶一點青）推。
            let mix = |c: u8, target: f32| -> u8 { (c as f32 + (a * target - c as f32) * k).clamp(0.0, a) as u8 };
            p[0] = mix(p[0], tint[0]);
            p[1] = mix(p[1], tint[1]);
            p[2] = mix(p[2], tint[2]);
        }
    }
    out
}

/// 系統匣圖示：深色圓角方塊裡三根由低到高的霓虹 LED 柱。回傳未預乘的 BGRA。
pub fn tray_icon(size: i32) -> Vec<[u8; 4]> {
    let f = size as f32 / 32.0;
    let mut cv = Canvas::new(size, size);
    cv.rrect(f, f, 30.0 * f, 30.0 * f, 7.0 * f, PANEL, 1.0, Some(PANEL_TOP));
    cv.rrect_stroke(1.5 * f, 1.5 * f, 29.0 * f, 29.0 * f, 6.5 * f, 1.5 * f, NEON, 0.9);
    for (i, (hgt, c)) in [(8.0, NEON), (13.0, NEON), (18.0, WARN)].iter().enumerate() {
        let x = (8.0 + i as f32 * 6.0) * f;
        let y = (25.0 - hgt) * f;
        cv.glow(x, y, 4.0 * f, hgt * f, 3.0 * f, *c, 0.35);
        cv.rrect(x, y, 4.0 * f, hgt * f, 1.0 * f, *c, 1.0, None);
    }
    cv.px
        .iter()
        .map(|p| {
            let q = |v: f32| (v * 255.0).round().clamp(0.0, 255.0) as u8;
            [q(p[2]), q(p[1]), q(p[0]), q(p[3])]
        })
        .collect()
}

// ---------- 環境設定精靈 ----------

use crate::providers::Provider;
use crate::setup::{self, ItemStatus, RunMode, State};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SetupAction {
    Close,
    Refresh,
    Run(Provider, RunMode),
    Copy(Provider),
    Docs(Provider),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct HitBox {
    /// [left, top, right, bottom]，以 Frame 像素為單位（含陰影偏移）。
    pub rect: [i32; 4],
    pub action: SetupAction,
}

impl HitBox {
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.rect[0] && x < self.rect[2] && y >= self.rect[1] && y < self.rect[3]
    }
}

pub struct SetupView<'a> {
    pub items: &'a [ItemStatus],
    pub hover: Option<SetupAction>,
    pub pressed: Option<SetupAction>,
    /// 底部暫時提示（例如複製成功或啟動錯誤）；None 時顯示預設操作說明。
    pub notice: Option<&'a str>,
    pub light: bool,
}

#[derive(Clone, Copy)]
enum BtnStyle {
    Accent,
    Warn,
    Ghost,
    Disabled,
}

/// 畫出環境設定精靈 HUD 視窗；回傳畫面、陰影偏移量、以及所有按鈕的點擊區域。
pub fn setup_wizard(view: &SetupView<'_>, scale: f32) -> (Frame, i32, Vec<HitBox>) {
    let s = |v: f32| (v * scale).round() as i32;
    let f = |v: f32| v * scale;
    let th = theme(view.light);
    let ready_c = if view.light { hex(0x0E8F5B) } else { hex(0x1CE89B) };
    let head_c = if view.light { hex(0x07657F) } else { hex(0x8FE8FF) };
    let card_bg = if view.light { hex(0xFFFFFF) } else { hex(0x0C1520) };
    let code_bg = if view.light { hex(0xEAF2F7) } else { hex(0x070E17) };

    unsafe {
        let title_f = TextMask::new(s(16.0), 700, "Microsoft JhengHei UI");
        let name_f = TextMask::new(s(14.5), 700, "Microsoft JhengHei UI");
        let body_f = TextMask::new(s(12.5), 400, "Microsoft JhengHei UI");
        let small_f = TextMask::new(s(11.5), 600, "Microsoft JhengHei UI");
        let btn_f = TextMask::new(s(12.0), 600, "Microsoft JhengHei UI");
        let btn_sm_f = TextMask::new(s(11.0), 400, "Microsoft JhengHei UI");
        let mono_f = TextMask::new(s(11.0), 400, "Cascadia Mono");
        let badge_f = TextMask::new(s(12.0), 700, "Cascadia Mono");

        let shadow = s(14.0);
        let pad_x = s(22.0);
        let pad_y = s(18.0);
        let card_w = s(652.0);
        let inner_w = card_w - pad_x * 2;
        let header_h = s(56.0);
        let header_gap = s(12.0);
        let item_h = s(84.0);
        let item_gap = s(8.0);
        let footer_gap = s(14.0);
        let footer_h = s(42.0);
        let items_h = view.items.len() as i32 * item_h + (view.items.len() as i32 - 1).max(0) * item_gap;
        let card_h = pad_y + header_h + header_gap + items_h + footer_gap + footer_h + s(14.0);

        let (w, h) = (card_w + shadow * 2, card_h + shadow * 2);
        let mut cv = Canvas::new(w, h);
        let (x0, y0, cw, ch) = (shadow as f32, shadow as f32, card_w as f32, card_h as f32);
        let radius = f(8.0);

        // 外框柔和陰影。
        let dy = f(4.0);
        let n = shadow.max(1);
        for k in 0..n {
            let e = k as f32;
            let a = 0.055 * (1.0 - e / n as f32).powi(2) * if view.light { 0.55 } else { 1.0 };
            cv.rrect(x0 - e, y0 - e + dy, cw + 2.0 * e, ch + 2.0 * e, radius + e, hex(0x000000), a, None);
        }
        cv.rrect(x0, y0, cw, ch, radius, th.panel, 0.99, Some(th.panel_top));
        // 淡掃描線。
        let step = s(4.0).max(2);
        let mut sy = y0 as i32 + 2;
        while (sy as f32) < y0 + ch - 2.0 {
            for sx in (x0 as i32 + 3)..((x0 + cw) as i32 - 3) {
                cv.blend(sx, sy, th.accent, th.scan_alpha * 0.8);
            }
            sy += step;
        }
        cv.rrect_stroke(x0 + 0.5, y0 + 0.5, cw - 1.0, ch - 1.0, radius, 1.0, th.accent, th.border_alpha.1);

        // 四角 HUD 括號。
        let arm = s(10.0);
        let t = s(1.5).max(1);
        let (l, tp, r, b) = (x0 as i32, y0 as i32, (x0 + cw) as i32, (y0 + ch) as i32);
        for (cx, cy, dx, dy) in [(l, tp, 1, 1), (r, tp, -1, 1), (l, b, 1, -1), (r, b, -1, -1)] {
            let hx = if dx > 0 { cx } else { cx - arm };
            let vy = if dy > 0 { cy } else { cy - arm };
            let hy = if dy > 0 { cy } else { cy - t };
            let vx = if dx > 0 { cx } else { cx - t };
            cv.fill(hx, hy, arm, t, th.accent, 0.92);
            cv.fill(vx, vy, t, arm, th.accent, 0.92);
        }

        let mut hits = Vec::new();

        // 畫一顆按鈕並記錄點擊區域。
        let draw_btn = |cv: &mut Canvas,
                        hits: &mut Vec<HitBox>,
                        bx: i32,
                        by: i32,
                        bw: i32,
                        bh: i32,
                        label: &str,
                        font: &TextMask,
                        style: BtnStyle,
                        action: SetupAction| {
            let hovered = view.hover == Some(action) && !matches!(style, BtnStyle::Disabled);
            let pressed = view.pressed == Some(action) && !matches!(style, BtnStyle::Disabled);
            let (fill_c, fill_a, border_c, border_a, text_c, text_a) = match style {
                BtnStyle::Accent => (
                    th.accent,
                    if pressed { 0.34 } else if hovered { 0.24 } else { 0.14 },
                    th.accent,
                    if hovered { 0.95 } else { 0.70 },
                    if view.light { hex(0x064D60) } else { hex(0xE8FCFF) },
                    1.0,
                ),
                BtnStyle::Warn => (
                    th.warn,
                    if pressed { 0.34 } else if hovered { 0.24 } else { 0.14 },
                    th.warn,
                    if hovered { 0.95 } else { 0.72 },
                    if view.light { hex(0x7A4200) } else { hex(0xFFF3DC) },
                    1.0,
                ),
                BtnStyle::Ghost => (
                    th.accent,
                    if pressed { 0.20 } else if hovered { 0.11 } else { 0.03 },
                    th.accent,
                    if hovered { 0.65 } else { 0.28 },
                    if hovered { th.value } else { th.label },
                    0.95,
                ),
                BtnStyle::Disabled => (th.idle, 0.08, th.idle, 0.25, th.idle, 0.8),
            };
            if hovered && !view.light && matches!(style, BtnStyle::Accent | BtnStyle::Warn) {
                cv.glow(bx as f32, by as f32, bw as f32, bh as f32, f(4.0), border_c, 0.18);
            }
            cv.rrect(bx as f32, by as f32, bw as f32, bh as f32, f(4.5), fill_c, fill_a, None);
            cv.rrect_stroke(bx as f32 + 0.5, by as f32 + 0.5, bw as f32 - 1.0, bh as f32 - 1.0, f(4.5), 1.0, border_c, border_a);
            let (tw, th_px) = font.measure(label);
            let tx = bx + (bw - tw) / 2;
            let base = by + (bh - th_px) / 2 + font.ascent();
            font.draw(cv, label, tx, base, text_c, text_a);
            if !matches!(style, BtnStyle::Disabled) {
                hits.push(HitBox { rect: [bx, by, bx + bw, by + bh], action });
            }
        };

        // ---------- 標題列 ----------
        let ix = shadow + pad_x;
        let hy = shadow + pad_y;
        // 左上角迷你三柱 LED 圖示（呼應系統匣圖示）。
        let logo_sz = s(20.0);
        cv.rrect(ix as f32, (hy + s(1.0)) as f32, logo_sz as f32, logo_sz as f32, f(4.0), PANEL, 1.0, Some(PANEL_TOP));
        cv.rrect_stroke(ix as f32 + 0.5, (hy + s(1.0)) as f32 + 0.5, logo_sz as f32 - 1.0, logo_sz as f32 - 1.0, f(4.0), 1.0, th.accent, 0.85);
        for (i, (bar_h, c)) in [(5.0, th.accent), (8.5, th.accent), (12.0, th.warn)].iter().enumerate() {
            let bx = ix as f32 + f(4.0 + i as f32 * 4.5);
            let by = (hy + s(1.0)) as f32 + f(16.0 - bar_h);
            cv.rrect(bx, by, f(2.6), f(*bar_h), f(0.8), *c, 1.0, None);
        }
        let (_, title_h) = title_f.measure("環境設定");
        let title_base = hy + (s(22.0) - title_h) / 2 + title_f.ascent();
        title_f.draw(&mut cv, "AI QUOTA BAR  ·  環境設定", ix + logo_sz + s(10.0), title_base, head_c, 1.0);
        let (_, sub_h) = body_f.measure("說明");
        let sub_base = hy + s(28.0) + (s(20.0) - sub_h) / 2 + body_f.ascent();
        body_f.draw(
            &mut cv,
            "偵測各家 AI 工具與登入狀態；設定完成後，額度會自動出現在工作列。",
            ix,
            sub_base,
            th.label,
            0.95,
        );

        // 右上角關閉按鈕「×」。
        let close_sz = s(28.0);
        let close_x = shadow + card_w - pad_x - close_sz;
        let close_y = hy - s(2.0);
        let close_hov = view.hover == Some(SetupAction::Close);
        let close_prs = view.pressed == Some(SetupAction::Close);
        if close_hov || close_prs {
            let bg = if close_prs { th.crit } else { th.accent };
            cv.rrect(close_x as f32, close_y as f32, close_sz as f32, close_sz as f32, f(5.0), bg, if close_prs { 0.30 } else { 0.16 }, None);
            cv.rrect_stroke(close_x as f32 + 0.5, close_y as f32 + 0.5, close_sz as f32 - 1.0, close_sz as f32 - 1.0, f(5.0), 1.0, bg, 0.7);
        }
        let (xw, xh) = title_f.measure("×");
        title_f.draw(
            &mut cv,
            "×",
            close_x + (close_sz - xw) / 2,
            close_y + (close_sz - xh) / 2 + title_f.ascent() - s(1.0),
            if close_hov { th.value } else { th.label },
            0.95,
        );
        hits.push(HitBox { rect: [close_x, close_y, close_x + close_sz, close_y + close_sz], action: SetupAction::Close });

        // 標題分隔線。
        let div_y = hy + header_h - s(2.0);
        for xx in ix..(ix + inner_w) {
            cv.blend(xx, div_y, th.accent, 0.22);
        }

        // ---------- 四家服務卡片 ----------
        let mut cy = hy + header_h + header_gap;
        let icon_sz = s(34.0);
        let right_col_w = s(138.0);
        let card_pad = s(14.0);
        let mid_x = ix + card_pad + icon_sz + s(14.0);
        let btn_x = ix + inner_w - card_pad - right_col_w;
        let mid_max_w = (btn_x - mid_x - s(14.0)).max(s(120.0));

        for item in view.items {
            let sp = setup::spec(item.provider);
            let (status_c, border_a) = match item.state {
                State::Ready => (ready_c, if view.light { 0.55 } else { 0.36 }),
                State::NeedsLogin => (th.warn, if view.light { 0.55 } else { 0.32 }),
                State::NotInstalled => (th.idle, if view.light { 0.35 } else { 0.22 }),
                State::Checking => (th.accent, 0.30),
                State::Error => (th.crit, 0.40),
            };
            let card_border = match item.state {
                State::Ready => ready_c,
                State::NeedsLogin => th.warn,
                State::Error => th.crit,
                _ => th.accent,
            };
            cv.rrect(ix as f32, cy as f32, inner_w as f32, item_h as f32, f(6.0), card_bg, if view.light { 0.94 } else { 0.95 }, None);
            cv.rrect_stroke(ix as f32 + 0.5, cy as f32 + 0.5, inner_w as f32 - 1.0, item_h as f32 - 1.0, f(6.0), 1.0, card_border, border_a);

            // 左側圖示（有 App 圖示就畫圖示，否則畫 HUD 縮寫徽章）。
            let ic_x = ix + card_pad;
            let ic_y = cy + (item_h - icon_sz) / 2;
            if let Some(icon) = crate::icons::get(item.provider, icon_sz, view.light) {
                let alpha = if item.state == State::NotInstalled { 0.65 } else { 1.0 };
                for yy in 0..icon.size {
                    for xx in 0..icon.size {
                        let p = icon.px[(yy * icon.size + xx) as usize];
                        cv.blend(ic_x + xx, ic_y + yy, Rgb(p[0], p[1], p[2]), p[3] * alpha);
                    }
                }
            } else {
                cv.rrect(ic_x as f32, ic_y as f32, icon_sz as f32, icon_sz as f32, f(6.0), th.accent, if view.light { 0.12 } else { 0.10 }, None);
                cv.rrect_stroke(ic_x as f32 + 0.5, ic_y as f32 + 0.5, icon_sz as f32 - 1.0, icon_sz as f32 - 1.0, f(6.0), 1.0, th.accent, 0.40);
                let (bw, bh) = badge_f.measure(sp.badge);
                badge_f.draw(&mut cv, sp.badge, ic_x + (icon_sz - bw) / 2, ic_y + (icon_sz - bh) / 2 + badge_f.ascent(), head_c, 0.95);
            }
            // 圖示右下角狀態燈。
            let lr = f(3.6);
            let (lx, ly) = ((ic_x + icon_sz) as f32 - lr * 0.35, (ic_y + icon_sz) as f32 - lr * 0.35);
            cv.circle(lx, ly, lr + f(1.5), card_bg, 1.0);
            if !view.light && item.state != State::NotInstalled {
                cv.glow(lx - lr, ly - lr, lr * 2.0, lr * 2.0, f(5.0), status_c, 0.38);
            }
            cv.circle(lx, ly, lr, status_c, 1.0);

            // 中間第 1 行：服務名稱 ＋ 狀態標籤。
            let (nw, nh) = name_f.measure(item.provider.name());
            let row1_y = cy + s(9.0);
            let row1_h = s(20.0);
            name_f.draw(&mut cv, item.provider.name(), mid_x, row1_y + (row1_h - nh) / 2 + name_f.ascent(), th.value, 1.0);

            let badge_txt = if item.state == State::Ready { format!("✓ {}", item.badge) } else { item.badge.clone() };
            let (pw, ph) = small_f.measure(&badge_txt);
            let pill_x = mid_x + nw + s(10.0);
            let pill_w = pw + s(12.0);
            let pill_h = s(19.0);
            let pill_y = row1_y + (row1_h - pill_h) / 2;
            cv.rrect(pill_x as f32, pill_y as f32, pill_w as f32, pill_h as f32, f(4.0), status_c, if view.light { 0.14 } else { 0.16 }, None);
            cv.rrect_stroke(pill_x as f32 + 0.5, pill_y as f32 + 0.5, pill_w as f32 - 1.0, pill_h as f32 - 1.0, f(4.0), 1.0, status_c, 0.50);
            small_f.draw(&mut cv, &badge_txt, pill_x + s(6.0), pill_y + (pill_h - ph) / 2 + small_f.ascent(), status_c, 1.0);

            // 中間第 2 行：詳細狀態說明。
            let row2_y = cy + s(32.0);
            let detail_fit = body_f.fit_text(&item.detail, mid_max_w);
            let (_, dh) = body_f.measure(&detail_fit);
            let detail_c = match item.state {
                State::Error => th.crit,
                State::NeedsLogin => th.warn,
                _ => th.label,
            };
            body_f.draw(&mut cv, &detail_fit, mid_x, row2_y + (s(18.0) - dh) / 2 + body_f.ascent(), detail_c, 0.96);

            // 中間第 3 行：官方指令預覽（已就緒時顯示工具名稱）。
            let row3_y = cy + s(54.0);
            let row3_h = s(21.0);
            if !item.command.is_empty() {
                let code_txt = mono_f.fit_text(&format!("> {}", item.command), mid_max_w - s(12.0));
                let (cw_txt, ch_txt) = mono_f.measure(&code_txt);
                let pill_cw = (cw_txt + s(12.0)).min(mid_max_w);
                cv.rrect(mid_x as f32, row3_y as f32, pill_cw as f32, row3_h as f32, f(4.0), code_bg, 0.95, None);
                cv.rrect_stroke(mid_x as f32 + 0.5, row3_y as f32 + 0.5, pill_cw as f32 - 1.0, row3_h as f32 - 1.0, f(4.0), 1.0, th.accent, 0.18);
                mono_f.draw(
                    &mut cv,
                    &code_txt,
                    mid_x + s(6.0),
                    row3_y + (row3_h - ch_txt) / 2 + mono_f.ascent(),
                    if view.light { hex(0x0B566B) } else { hex(0x9CE8FA) },
                    0.95,
                );
            } else {
                let tool_txt = body_f.fit_text(&format!("來源工具：{}", sp.tool), mid_max_w);
                let (_, th_txt) = body_f.measure(&tool_txt);
                body_f.draw(&mut cv, &tool_txt, mid_x, row3_y + (row3_h - th_txt) / 2 + body_f.ascent(), th.idle, 0.95);
            }

            // 右側操作按鈕區。
            let primary_h = s(30.0);
            let sub_h = s(24.0);
            let sub_gap = s(6.0);
            let btns_y = cy + (item_h - (primary_h + sub_gap + sub_h)) / 2;

            let (p_label, p_style) = match (item.primary_label, &item.state, item.running) {
                (Some(lbl), _, true) => (lbl, BtnStyle::Disabled),
                (Some(lbl), State::NotInstalled, false) => (lbl, BtnStyle::Accent),
                (Some(lbl), State::NeedsLogin | State::Error, false) => (lbl, BtnStyle::Warn),
                (Some(lbl), State::Ready, false) => (lbl, BtnStyle::Ghost),
                (Some(lbl), State::Checking, false) => (lbl, BtnStyle::Disabled),
                (None, State::NotInstalled, _) => ("需要瀏覽器", BtnStyle::Disabled),
                (None, _, _) => ("檢查中…", BtnStyle::Disabled),
            };
            draw_btn(
                &mut cv,
                &mut hits,
                btn_x,
                btns_y,
                right_col_w,
                primary_h,
                p_label,
                &btn_f,
                p_style,
                SetupAction::Run(item.provider, item.mode),
            );

            let copy_w = s(76.0);
            let docs_w = right_col_w - copy_w - sub_gap;
            let row_sub_y = btns_y + primary_h + sub_gap;
            draw_btn(&mut cv, &mut hits, btn_x, row_sub_y, copy_w, sub_h, "複製指令", &btn_sm_f, BtnStyle::Ghost, SetupAction::Copy(item.provider));
            draw_btn(&mut cv, &mut hits, btn_x + copy_w + sub_gap, row_sub_y, docs_w, sub_h, "官網", &btn_sm_f, BtnStyle::Ghost, SetupAction::Docs(item.provider));

            cy += item_h + item_gap;
        }

        // ---------- 底部列 ----------
        let foot_div_y = cy - item_gap + footer_gap / 2;
        for xx in ix..(ix + inner_w) {
            cv.blend(xx, foot_div_y, th.accent, 0.20);
        }
        let fy = cy - item_gap + footer_gap;
        let close_w = s(66.0);
        let refresh_w = s(88.0);
        let foot_btn_h = s(28.0);
        let foot_btn_y = fy + (footer_h - foot_btn_h) / 2;
        let close_bx = ix + inner_w - close_w;
        let refresh_bx = close_bx - s(8.0) - refresh_w;

        let notice_max_w = (refresh_bx - ix - s(14.0)).max(s(120.0));
        let (notice_txt, notice_c) = match view.notice {
            Some(msg) => (body_f.fit_text(msg, notice_max_w), head_c),
            None => (
                body_f.fit_text("點擊「安裝並登入」會開啟 PowerShell（Gemini 則開啟專屬瀏覽器視窗）。", notice_max_w),
                th.label,
            ),
        };
        let (_, nh_f) = body_f.measure(&notice_txt);
        body_f.draw(&mut cv, &notice_txt, ix, fy + (footer_h - nh_f) / 2 + body_f.ascent(), notice_c, 0.95);

        draw_btn(&mut cv, &mut hits, refresh_bx, foot_btn_y, refresh_w, foot_btn_h, "重新檢查", &btn_f, BtnStyle::Accent, SetupAction::Refresh);
        draw_btn(&mut cv, &mut hits, close_bx, foot_btn_y, close_w, foot_btn_h, "關閉", &btn_f, BtnStyle::Ghost, SetupAction::Close);

        (cv.into_frame_exact(), shadow, hits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sheen_brightens_inside_panel_only() {
        // 左半透明（面板外），右半是不透明的深色面板。
        let (w, h) = (40, 10);
        let mut px = vec![[0u8, 0, 0, 0]; (w * h) as usize];
        for y in 0..h {
            for x in 20..w {
                px[(y * w + x) as usize] = [20, 15, 10, 240];
            }
        }
        let base = Frame { w, h, px };
        let out = sheen(&base, 0.5, 1.0, false);
        let mut brighter = 0;
        for (a, b) in base.px.iter().zip(&out.px) {
            if a[3] == 0 {
                assert_eq!(a, b, "面板外不能被畫上光");
            }
            assert!(b[0] <= b[3] && b[1] <= b[3] && b[2] <= b[3], "預乘 alpha 不能超過 alpha");
            assert_eq!(a[3], b[3], "透明度不變");
            if b[0] > a[0] {
                brighter += 1;
            }
        }
        assert!(brighter > 0, "亮帶經過的地方要變亮");
        // 動畫開始前與結束後，亮帶都在畫面外。
        assert_eq!(sheen(&base, 0.0, 1.0, false).px, base.px);
        assert_eq!(sheen(&base, 1.0, 1.0, false).px, base.px);
        assert_eq!(sheen(&base, 1.0, 1.0, true).px, base.px);
    }

    #[test]
    fn empty_setup_banner_is_compact() {
        let m = Model {
            blocks: vec![Block { provider: None, name: "點此設定 AI 環境".into(), rows: vec![], stale: false }],
            dark: true,
            light: false,
            hover: false,
            show_remaining: false,
            compact: false,
        };
        let f = render(&m, 40, 1.0);
        assert!(f.w > 90 && f.w < 220, "橫幅寬度應緊湊，實際 {}", f.w);
        assert_eq!(f.h, 40);
    }

    #[test]
    fn compact_mode_is_noticeably_narrower_than_full() {
        let row = |l: &str, u: f64| Row { label: l.into(), used: Some(u) };
        let blocks = vec![
            Block { provider: None, name: "CLAUDE".into(), rows: vec![row("5H", 36.0), row("7D", 78.0)], stale: false },
            Block { provider: None, name: "CODEX".into(), rows: vec![row("5H", 12.0), row("7D", 35.0)], stale: false },
            Block { provider: None, name: "COPILOT".into(), rows: vec![row("PREM", 63.0)], stale: false },
        ];
        let full = render(&Model { blocks: blocks.clone(), dark: true, light: false, hover: false, show_remaining: false, compact: false }, 48, 1.25);
        let compact = render(&Model { blocks, dark: true, light: false, hover: false, show_remaining: false, compact: true }, 48, 1.25);
        assert_eq!(full.h, compact.h);
        assert!(compact.w < full.w - 40, "精簡模式應明顯變窄：full={}, compact={}", full.w, compact.w);
    }

    #[test]
    fn setup_wizard_produces_non_overlapping_hitboxes() {
        use crate::model::{FetchError, Quota, Window};
        let q = Quota {
            plan: Some("pro".into()),
            windows: vec![Window { short: "5H".into(), name: "5 小時".into(), used: 20.0, resets_at: None, detail: None }],
            extra: vec![],
        };
        let items = vec![
            setup::diagnose(Provider::Claude, true, Some(&q), None, true, false),
            setup::diagnose(Provider::Codex, true, None, Some(&FetchError::NotSetUp("找不到".into())), true, false),
            setup::diagnose(Provider::Copilot, true, None, Some(&FetchError::NotSetUp("找不到".into())), false, false),
            setup::diagnose(Provider::Antigravity, true, None, Some(&FetchError::LoginExpired("過期".into())), true, false),
            setup::diagnose(Provider::Gemini, true, None, Some(&FetchError::NotSetUp("找不到".into())), true, false),
        ];
        let view = SetupView { items: &items, hover: None, pressed: None, notice: None, light: false };
        let (frame, shadow, hits) = setup_wizard(&view, 1.0);
        assert!(frame.w > 600 && frame.h > 550);
        assert!(shadow > 0);
        // 5 家 × (主按鈕 + 複製 + 官網) + 關閉× + 重新檢查 + 關閉 = 18 個點擊區。
        assert_eq!(hits.len(), 18);
        for (i, a) in hits.iter().enumerate() {
            assert!(a.rect[0] >= shadow && a.rect[2] <= frame.w - shadow);
            assert!(a.rect[1] >= shadow && a.rect[3] <= frame.h - shadow);
            for b in &hits[i + 1..] {
                let overlap = a.rect[0] < b.rect[2] && a.rect[2] > b.rect[0] && a.rect[1] < b.rect[3] && a.rect[3] > b.rect[1];
                assert!(!overlap, "按鈕重疊：{a:?} vs {b:?}");
            }
        }
    }

    /// 視覺檢視環境設定精靈用：`PREVIEW_DIR=<資料夾> cargo test setup_preview -- --ignored`。
    #[test]
    #[ignore]
    fn setup_preview() {
        use crate::model::{FetchError, Quota, Window};
        let dir = std::env::var("PREVIEW_DIR").expect("PREVIEW_DIR");
        let q = Quota {
            plan: Some("pro".into()),
            windows: vec![Window { short: "5H".into(), name: "5 小時".into(), used: 25.0, resets_at: None, detail: None }],
            extra: vec![],
        };
        let items = vec![
            setup::diagnose(Provider::Claude, true, Some(&q), None, true, false),
            setup::diagnose(Provider::Codex, true, None, Some(&FetchError::NotSetUp("找不到".into())), true, false),
            setup::diagnose(Provider::Copilot, true, None, Some(&FetchError::NotSetUp("找不到".into())), false, false),
            setup::diagnose(Provider::Antigravity, true, None, Some(&FetchError::NotSetUp("找不到".into())), false, false),
            setup::diagnose(Provider::Gemini, true, None, Some(&FetchError::NotSetUp("找不到".into())), true, false),
        ];
        for (light, bg, name) in [(false, [0x22, 0x1E, 0x1A], "setup-dark"), (true, [0xEE, 0xEA, 0xE6], "setup-light")] {
            let view = SetupView {
                items: &items,
                hover: Some(SetupAction::Run(Provider::Copilot, RunMode::InstallAndLogin)),
                pressed: None,
                notice: None,
                light,
            };
            let (f, _, _) = setup_wizard(&view, 1.25);
            let mut out = Vec::new();
            let row_len = (f.w * 3 + 3) & !3;
            let size = 54 + row_len * f.h;
            out.extend(b"BM");
            out.extend((size as u32).to_le_bytes());
            out.extend([0u8; 4]);
            out.extend(54u32.to_le_bytes());
            out.extend(40u32.to_le_bytes());
            out.extend(f.w.to_le_bytes());
            out.extend(f.h.to_le_bytes());
            out.extend(1u16.to_le_bytes());
            out.extend(24u16.to_le_bytes());
            out.extend([0u8; 24]);
            for y in (0..f.h).rev() {
                let start = out.len();
                for x in 0..f.w {
                    let px = f.px[(y * f.w + x) as usize];
                    let a = px[3] as u32;
                    for c in 0..3 {
                        out.push((px[c] as u32 + bg[c] as u32 * (255 - a) / 255).min(255) as u8);
                    }
                }
                out.resize(start + row_len as usize, 0);
            }
            std::fs::write(format!("{dir}/{name}.bmp"), out).unwrap();
        }
    }

    /// 預覽用：`PREVIEW_DIR=<資料夾> cargo test --release preview -- --ignored`，
    /// 把深淺色兩種主題疊在工作列底色上存成 BMP。
    #[test]
    #[ignore]
    fn preview() {
        use crate::providers::Provider;
        let dir = std::env::var("PREVIEW_DIR").expect("PREVIEW_DIR");
        let row = |l: &str, u: f64| Row { label: l.into(), used: Some(u) };
        let blocks = vec![
            Block { provider: Some(Provider::Claude), name: "CLAUDE".into(), rows: vec![row("5H", 36.0), row("7D", 78.0)], stale: false },
            Block { provider: Some(Provider::Codex), name: "CODEX".into(), rows: vec![row("30D", 0.0)], stale: false },
            Block { provider: Some(Provider::Copilot), name: "COPILOT".into(), rows: vec![row("PREM", 93.0)], stale: false },
            Block { provider: Some(Provider::Antigravity), name: "AGY".into(), rows: vec![row("5H", 23.0), row("7D", 51.0)], stale: true },
        ];
        for (light, dark_bar, bg, name) in [(false, true, [0x1C, 0x1C, 0x1C], "dark"), (true, false, [0xEE, 0xEE, 0xEE], "light")] {
            for scale in [1.0f32, 1.25, 1.5] {
                let h = (40.0 * scale) as i32;
                let m = Model { blocks: blocks.clone(), dark: dark_bar, light, hover: false, show_remaining: false, compact: false };
                let f = render(&m, h, scale);
                let (w, h) = (f.w + 20, f.h);
                let mut out = Vec::new();
                let row_len = (w * 3 + 3) & !3;
                let size = 54 + row_len * h;
                out.extend(b"BM");
                out.extend((size as u32).to_le_bytes());
                out.extend([0u8; 4]);
                out.extend(54u32.to_le_bytes());
                out.extend(40u32.to_le_bytes());
                out.extend(w.to_le_bytes());
                out.extend(h.to_le_bytes());
                out.extend(1u16.to_le_bytes());
                out.extend(24u16.to_le_bytes());
                out.extend([0u8; 24]);
                for y in (0..h).rev() {
                    let start = out.len();
                    for x in 0..w {
                        let fx = x - 10;
                        let px = if fx >= 0 && fx < f.w { f.px[(y * f.w + fx) as usize] } else { [0, 0, 0, 0] };
                        let a = px[3] as u32;
                        for c in 0..3 {
                            out.push((px[c] as u32 + bg[c] as u32 * (255 - a) / 255).min(255) as u8);
                        }
                    }
                    out.resize(start + row_len as usize, 0);
                }
                std::fs::write(format!("{dir}/{name}-{scale}.bmp"), out).unwrap();
            }
        }
    }

    /// 作品集封面用：`PREVIEW_DIR=<資料夾> cargo test --release cover -- --ignored`，
    /// 以大倍率輸出小工具（和光澤掃到一半的版本），格式是 w、h（u32）後接預乘 BGRA。
    #[test]
    #[ignore]
    fn cover() {
        use crate::providers::Provider;
        let dir = std::env::var("PREVIEW_DIR").expect("PREVIEW_DIR");
        let scale: f32 = std::env::var("COVER_SCALE").ok().and_then(|v| v.parse().ok()).unwrap_or(2.25);
        let row = |l: &str, u: f64| Row { label: l.into(), used: Some(u) };
        let blocks = vec![
            Block { provider: Some(Provider::Claude), name: "CLAUDE".into(), rows: vec![row("5H", 43.0), row("7D", 81.0)], stale: false },
            Block { provider: Some(Provider::Codex), name: "CODEX".into(), rows: vec![row("5H", 12.0), row("7D", 35.0)], stale: false },
            Block { provider: Some(Provider::Copilot), name: "COPILOT".into(), rows: vec![row("PREM", 63.0)], stale: false },
            Block { provider: Some(Provider::Antigravity), name: "AGY".into(), rows: vec![row("5H", 18.0), row("7D", 45.0)], stale: false },
        ];
        let save = |f: &Frame, name: &str| {
            let mut out = Vec::new();
            out.extend((f.w as u32).to_le_bytes());
            out.extend((f.h as u32).to_le_bytes());
            for p in &f.px {
                out.extend(p);
            }
            std::fs::write(format!("{dir}/{name}.raw"), out).unwrap();
        };
        let tl = |kind, text: &str, used| TipLine { kind, text: text.into(), used };
        let tip = vec![
            tl(TipKind::Header, "Claude（pro）", None),
            tl(TipKind::Body, "5 小時：已用 43%（剩 57%），16:40 重置（2 小時 10 分後）", Some(43.0)),
            tl(TipKind::Body, "每週：已用 81%（剩 19%），11/28 08:00 重置（2 天 17 小時後）", Some(81.0)),
            tl(TipKind::Header, "Codex（plus）", None),
            tl(TipKind::Body, "5 小時：已用 12%（剩 88%），18:05 重置（3 小時 35 分後）", Some(12.0)),
            tl(TipKind::Body, "每週：已用 35%（剩 65%），12/1 09:00 重置（5 天 18 小時後）", Some(35.0)),
            tl(TipKind::Header, "Copilot（business）", None),
            tl(TipKind::Body, "進階請求：已用 63%（剩 37%），剩 703 / 1900 次，12/1 08:00 重置（5 天 17 小時後）", Some(63.0)),
            tl(TipKind::Header, "Antigravity", None),
            tl(TipKind::Body, "5 小時：已用 2%（剩 98%），18:44 重置（4 小時 14 分後）", Some(2.0)),
            tl(TipKind::Body, "每週：已用 18%（剩 82%），12/1 09:21 重置（5 天 18 小時後）", Some(18.0)),
            tl(TipKind::Footer, "左鍵：立即更新　右鍵：選單", None),
        ];
        for (light, name) in [(false, "dark"), (true, "light")] {
            let tip_scale: f32 = std::env::var("TIP_SCALE").ok().and_then(|v| v.parse().ok()).unwrap_or(scale);
            save(&tooltip(&tip, tip_scale, light).0, &format!("tip-{name}"));
            let m = Model { blocks: blocks.clone(), dark: !light, light, hover: true, show_remaining: false, compact: false };
            let f = render(&m, (40.0 * scale).round() as i32, scale);
            save(&f, &format!("cover-{name}"));
            save(&sheen(&f, 0.42, scale, light), &format!("cover-{name}-sheen"));
        }
    }
}
