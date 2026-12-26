//! HTML has a header on the Windows clipboard, which says where in it the selection
//! is: https://learn.microsoft.com/en-us/windows/win32/dataxchg/html-clipboard-format

/// Firefox takes other text for something older than UTF-8.
const CHARSET: &[u8] = b"<meta http-equiv=\"content-type\" content=\"text/html; charset=utf-8\">";
const START: &str = "<!--StartFragment-->";
const END: &str = "<!--EndFragment-->";

/// Everything but the header, as the selection may need the styles that come before it.
pub fn from_windows(data: &[u8]) -> Vec<u8> {
    let data = &data[..data.iter().position(|b| *b == 0).unwrap_or(data.len())];
    let header = &data[..data.iter().position(|b| *b == b'<').unwrap_or(0)];
    let header = String::from_utf8_lossy(header);
    let offset = |name: &str| header.lines().find_map(|l| l.strip_prefix(name)?.trim().parse::<usize>().ok());
    let part = |start, end| data.get(offset(start)?..offset(end)?).filter(|p| !p.is_empty());
    // The first two may be missing, or -1.
    let html = part("StartHTML:", "EndHTML:").or_else(|| part("StartFragment:", "EndFragment:"));
    [CHARSET, html.unwrap_or(&data[header.len()..])].concat()
}

pub fn to_windows(html: &[u8]) -> Vec<u8> {
    let html = match html {
        [0xff, 0xfe, rest @ ..] => {
            let units: Vec<u16> = rest.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
            String::from_utf16_lossy(&units)
        }
        _ => String::from_utf8_lossy(html).into_owned(),
    };
    let html = html.trim_end_matches('\0');
    // The same length, so positions are too.
    let lower = html.to_ascii_lowercase();
    let body = lower.find("<body").and_then(|i| Some(i + lower[i..].find('>')? + 1));
    let (before, selection, after) = match body {
        Some(start) => {
            let end = lower.rfind("</body").filter(|e| *e >= start).unwrap_or(html.len());
            (&html[..start], &html[start..end], &html[end..])
        }
        None => ("<html><body>", html, "</body></html>"),
    };
    let header = |at: [usize; 4]| {
        format!(
            "Version:0.9\r\nStartHTML:{:010}\r\nEndHTML:{:010}\r\nStartFragment:{:010}\r\nEndFragment:{:010}\r\n",
            at[0], at[1], at[2], at[3]
        )
    };
    let start = header([0; 4]).len();
    let from = start + before.len() + START.len();
    let to = from + selection.len();
    let end = to + END.len() + after.len();
    format!("{}{before}{START}{selection}{END}{after}", header([start, end, from, to])).into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fragment(data: &[u8]) -> String {
        let text = std::str::from_utf8(data).unwrap();
        let at = |name: &str| text.lines().find_map(|l| l.strip_prefix(name)).unwrap().parse::<usize>().unwrap();
        assert_eq!(at("EndHTML:"), data.len());
        assert!(text[at("StartHTML:")..].starts_with('<'));
        text[at("StartFragment:")..at("EndFragment:")].to_string()
    }

    #[test]
    fn header_points_at_the_selection() {
        assert_eq!(fragment(&to_windows("<b>ž</b>".as_bytes())), "<b>ž</b>");
        let page = "<html><head><style>b{}</style></head><BODY lang=x>\n<b>ž</b></BODY></html>";
        assert_eq!(fragment(&to_windows(page.as_bytes())), "\n<b>ž</b>");
        let utf16: Vec<u8> = "\u{feff}<i>x</i>".encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(fragment(&to_windows(&utf16)), "<i>x</i>");
        assert_eq!(fragment(&to_windows(b"<body")), "<body");
    }

    #[test]
    fn header_is_removed() {
        let html = |data: &[u8]| String::from_utf8(from_windows(data)[CHARSET.len()..].to_vec()).unwrap();
        assert_eq!(html(&to_windows(b"x")), "<html><body><!--StartFragment-->x<!--EndFragment--></body></html>");
        assert_eq!(html(b"StartHTML:-1\r\nEndHTML:-1\r\nStartFragment:63\r\nEndFragment:66\r\n<b>abc</b>\0\0"), "abc");
        assert_eq!(html(b"StartHTML:5\r\nEndHTML:999\r\n<b>abc</b>"), "<b>abc</b>");
        assert_eq!(html(b"<b>abc</b>"), "<b>abc</b>");
        assert_eq!(html(b""), "");
    }
}
