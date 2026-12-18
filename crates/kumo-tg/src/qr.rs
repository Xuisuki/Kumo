use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use qrcode::{Color, QrCode};

/// Build the `tg://login?token=...` URL from raw Telegram login token bytes.
pub fn login_token_url(token: &[u8]) -> String {
    format!("tg://login?token={}", URL_SAFE_NO_PAD.encode(token))
}

/// Render a QR code as compact Unicode half-block characters suitable for macOS Terminal.
pub fn render_qr_terminal(url: &str) -> Result<String, qrcode::types::QrError> {
    let code = QrCode::new(url.as_bytes())?;
    let w = code.width();
    let quiet = 2usize;
    let total = w + quiet * 2;

    let is_dark = |x: usize, y: usize| -> bool {
        if x < quiet || y < quiet || x >= quiet + w || y >= quiet + w {
            false
        } else {
            code[(x - quiet, y - quiet)] == Color::Dark
        }
    };

    let mut out = String::new();
    let mut y = 0usize;
    while y < total {
        for x in 0..total {
            let top = is_dark(x, y);
            let bottom = if y + 1 < total {
                is_dark(x, y + 1)
            } else {
                false
            };
            // On dark terminals invert (white background with dark modules) or standard blocks.
            // Standard inverted blocks (█ = light, ' ' = dark) scan reliably on dark terminals.
            let ch = match (top, bottom) {
                (false, false) => '█',
                (false, true) => '▀',
                (true, false) => '▄',
                (true, true) => ' ',
            };
            out.push(ch);
        }
        out.push('\n');
        y += 2;
    }
    Ok(out)
}

/// Render a QR code as an inline SVG data URL (`data:image/svg+xml;base64,...`).
pub fn render_qr_svg_data_url(url: &str) -> Result<String, qrcode::types::QrError> {
    let code = QrCode::new(url.as_bytes())?;
    let w = code.width();
    let quiet = 2usize;
    let total = w + quiet * 2;
    let mut path = String::new();
    for y in 0..w {
        for x in 0..w {
            if code[(x, y)] == Color::Dark {
                path.push_str(&format!("M{},{}h1v1h-1z", x + quiet, y + quiet));
            }
        }
    }
    let svg = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {total} {total}" shape-rendering="crispEdges"><rect width="{total}" height="{total}" fill="#ffffff"/><path d="{path}" fill="#04121a"/></svg>"##
    );
    use base64::engine::general_purpose::STANDARD;
    Ok(format!(
        "data:image/svg+xml;base64,{}",
        STANDARD.encode(svg.as_bytes())
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qr_url_and_terminal_render() {
        let url = login_token_url(&[1, 2, 3, 4, 250, 255]);
        assert!(url.starts_with("tg://login?token="));
        let term = render_qr_terminal(&url).unwrap();
        assert!(term.lines().count() > 10);
        let data_url = render_qr_svg_data_url(&url).unwrap();
        assert!(data_url.starts_with("data:image/svg+xml;base64,"));
    }
}
