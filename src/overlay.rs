use ab_glyph::{FontArc, PxScale};
use chrono::{DateTime, Local};
use image::RgbImage;
use imageproc::drawing::draw_text_mut;
use std::sync::OnceLock;

/// Load a UI font from the system at runtime (no font shipped in the repo).
/// Order of preference: Consolas (monospace, stable width), Arial bold, Arial, Segoe UI.
fn font() -> &'static FontArc {
    static FONT: OnceLock<FontArc> = OnceLock::new();
    FONT.get_or_init(|| {
        let candidates = [
            r"C:\Windows\Fonts\consola.ttf",
            r"C:\Windows\Fonts\arialbd.ttf",
            r"C:\Windows\Fonts\arial.ttf",
            r"C:\Windows\Fonts\segoeui.ttf",
        ];
        for path in candidates {
            if let Ok(bytes) = std::fs::read(path) {
                if let Ok(f) = FontArc::try_from_vec(bytes) {
                    return f;
                }
            }
        }
        panic!("no usable system font found for the timestamp overlay");
    })
}

/// Burn the local wall-clock timestamp into the bottom-left corner of the frame.
pub fn burn_timestamp(img: &mut RgbImage, now: DateTime<Local>) {
    let text = now.format("%Y-%m-%d %H:%M:%S").to_string();
    let f = font();
    let scale = PxScale::from(24.0);
    let (w, h) = (img.width(), img.height());
    let x = 14.min(w.saturating_sub(200) as i32);
    let y = (h.saturating_sub(44) as i32).max(2);
    // Cheap outline: draw the text offset in black around the white main draw.
    // (imageproc 0.25 takes scale before font.)
    for (dx, dy) in [(2, 2), (0, 2), (2, 0), (-1, -1)] {
        draw_text_mut(img, image::Rgb([0, 0, 0]), x + dx, y + dy, scale, f, &text);
    }
    draw_text_mut(img, image::Rgb([255, 255, 255]), x, y, scale, f, &text);
}
