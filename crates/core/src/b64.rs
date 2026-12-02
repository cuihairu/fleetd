//! Base64 for outbound payloads (shared by tools config push and pkgmgr
//! config writes).
//!
//! Standard RFC 4648 alphabet with padding. Two call sites need it and the
//! impl must not drift: `mcp::tools` ships agent config to remote hosts
//! and `pkgmgr` ships cargo mirror snippets + Windows PowerShell payloads.
//! Both wrap the payload base64 so no quoting survives the transport.

/// RFC 4648 base64 with `=` padding.
pub fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(T[(n >> 6) as usize & 63] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(T[n as usize & 63] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// UTF-16LE then base64: `powershell -EncodedCommand` payload format. Zero
/// quotes survive any shell layer, so the outer cmd/PowerShell shell can
/// never mangle the payload.
pub fn utf16le_base64(s: &str) -> String {
    let mut bytes = Vec::with_capacity(s.len() * 2);
    for u in s.encode_utf16() {
        bytes.extend_from_slice(&u.to_le_bytes());
    }
    base64(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc4648_vectors() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foob"), "Zm9vYg==");
        assert_eq!(base64(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn utf16le_vector() {
        // "hi" -> UTF-16LE bytes 68 00 69 00 -> "aABpAA=="
        assert_eq!(utf16le_base64("hi"), "aABpAA==");
    }
}