// The canonical logo is assets/logo.jpg (Guna's supplied artwork).
// Some push routes can only carry text files, so the repo also ships
// assets/logo.jpg.b64; if the JPEG is absent at build time, decode it
// back so `include_bytes!` in main.rs always finds the real logo.
use std::path::Path;

fn main() {
    let jpg = Path::new("assets/logo.jpg");
    let b64 = Path::new("assets/logo.jpg.b64");
    println!("cargo:rerun-if-changed=assets/logo.jpg");
    println!("cargo:rerun-if-changed=assets/logo.jpg.b64");
    let jpg_ok = jpg.exists() && std::fs::metadata(jpg).map(|m| m.len() > 0).unwrap_or(false);
    if !jpg_ok && b64.exists() {
        let text = std::fs::read_to_string(b64).expect("read logo.jpg.b64");
        let bytes = base64_decode(text.trim()).expect("decode logo.jpg.b64");
        std::fs::write(jpg, bytes).expect("write assets/logo.jpg");
    }
}

fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let mut vals = Vec::with_capacity(input.len());
    for c in input.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => return None,
        };
        vals.push(v);
    }
    let mut out = Vec::with_capacity(vals.len() * 3 / 4);
    for chunk in vals.chunks(4) {
        if chunk.len() < 2 { break; }
        out.push((chunk[0] << 2) | (chunk[1] >> 4));
        if chunk.len() > 2 { out.push((chunk[1] << 4) | (chunk[2] >> 2)); }
        if chunk.len() > 3 { out.push((chunk[2] << 6) | chunk[3]); }
    }
    Some(out)
}
