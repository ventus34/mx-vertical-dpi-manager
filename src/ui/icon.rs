//! Programmatic 22x22 RGBA tray icon so no external asset files are required at runtime.

use tray_icon::Icon;

/// Build a crisp 22x22 ergonomic mouse silhouette icon for the system tray / menu bar.
pub fn build_tray_icon() -> Result<Icon, tray_icon::BadIcon> {
    const W: usize = 22;
    const H: usize = 22;
    let mut rgba = vec![0u8; W * H * 4];

    // Simple symmetric mouse shape with scroll-wheel notch.
    for y in 0..H {
        for x in 0..W {
            let fx = (x as f32 + 0.5) - (W as f32 / 2.0);
            let fy = (y as f32 + 0.5) - (H as f32 / 2.0);

            // Outer oval body: rx ~ 6.2, ry ~ 8.4
            let norm = (fx / 6.2).powi(2) + (fy / 8.4).powi(2);
            let inside = norm <= 1.0;
            let border = inside && norm >= 0.62;

            // Scroll wheel / top button cutout at center-top
            let in_wheel = fx.abs() <= 1.1 && (-5.8..=-1.6).contains(&fy);
            // Center seam near top
            let in_seam = fx.abs() <= 0.55 && (-8.2..=-1.2).contains(&fy);

            let alpha = if !inside || in_wheel || in_seam {
                0u8
            } else if border {
                255u8
            } else {
                215u8
            };

            if alpha > 0 {
                let idx = (y * W + x) * 4;
                if cfg!(target_os = "macos") {
                    // macOS template icon uses alpha channel only; black foreground works reliably.
                    rgba[idx] = 0;
                    rgba[idx + 1] = 0;
                    rgba[idx + 2] = 0;
                    rgba[idx + 3] = alpha;
                } else {
                    // Light foreground with darker border for Windows/Linux dark/mixed taskbars.
                    let c = if border { 36 } else { 242 };
                    rgba[idx] = c;
                    rgba[idx + 1] = c;
                    rgba[idx + 2] = c;
                    rgba[idx + 3] = alpha;
                }
            }
        }
    }

    Icon::from_rgba(rgba, W as u32, H as u32)
}
