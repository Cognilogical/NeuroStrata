use super::rust_lexemes::rust_literal_end;
use super::*;

/// Strips Rust comments from source, keeping string literals intact.
///
/// The census reads the result, so a comment can never satisfy one of its
/// assertions (`#228` C2). Raw strings, byte strings and char literals
/// are carried over verbatim; a lifetime (`'a`) is not a char literal and
/// survives untouched.
pub(in crate::store::ladybug::tests) fn strip_rust_comments(src: &str) -> Result<String, String> {
    let bytes = src.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            let mut depth = 1usize;
            let mut saw_newline = false;
            i += 2;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    if bytes[i] == b'\n' {
                        out.push(b'\n');
                        saw_newline = true;
                    }
                    i += 1;
                }
            }
            if depth > 0 {
                return Err("unterminated block comment".to_string());
            }
            if !saw_newline {
                out.push(b' ');
            }
            continue;
        }
        if let Some(end) = rust_literal_end(bytes, i)? {
            out.extend_from_slice(&bytes[i..end]);
            i = end;
            continue;
        }
        out.push(b);
        i += 1;
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

pub(in crate::store::ladybug::tests) fn mask_rust_literals_and_comments(
    src: &str,
) -> Result<String, String> {
    let bytes = src.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
            while i < bytes.len() && bytes[i] != b'\n' {
                out.push(b' ');
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let start = i;
            let mut depth = 1usize;
            i += 2;
            while i < bytes.len() && depth > 0 {
                if bytes.get(i) == Some(&b'/') && bytes.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if bytes.get(i) == Some(&b'*') && bytes.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if depth > 0 {
                return Err("unterminated block comment".to_string());
            }
            for &byte in &bytes[start..i] {
                out.push(if byte == b'\n' { b'\n' } else { b' ' });
            }
            continue;
        }
        if let Some(end) = rust_literal_end(bytes, i)? {
            for &byte in &bytes[i..end] {
                out.push(if byte == b'\n' { b'\n' } else { b' ' });
            }
            i = end;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}
