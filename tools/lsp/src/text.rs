//! Positions and words. LSP positions count UTF-16 code units; the ZAL lexer
//! counts characters (1-based columns).

use std::path::{Path, PathBuf};

pub fn line_of(text: &str, line0: usize) -> &str {
    text.split('\n').nth(line0).map(|l| l.strip_suffix('\r').unwrap_or(l)).unwrap_or("")
}

pub fn utf16_to_char(line: &str, col16: usize) -> usize {
    let mut n = 0;
    for (i, c) in line.chars().enumerate() {
        if n >= col16 {
            return i;
        }
        n += c.len_utf16();
    }
    line.chars().count()
}

pub fn char_to_utf16(line: &str, ci: usize) -> usize {
    line.chars().take(ci).map(char::len_utf16).sum()
}

pub fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Char range of the identifier touching `ci` (cursor before or inside it).
pub fn word_at(line: &str, ci: usize) -> Option<(usize, usize)> {
    let cs: Vec<char> = line.chars().collect();
    let mut s = ci.min(cs.len());
    while s > 0 && is_ident(cs[s - 1]) {
        s -= 1;
    }
    let mut e = ci.min(cs.len());
    while e < cs.len() && is_ident(cs[e]) {
        e += 1;
    }
    (e > s).then_some((s, e))
}

/// Identifier chain ending at the word under the cursor: `a.b.c` with the
/// cursor on `b` gives `[a, b]`.
pub fn chain_at(line: &str, ci: usize) -> Option<(Vec<String>, usize, usize)> {
    let cs: Vec<char> = line.chars().collect();
    let (s, e) = word_at(line, ci)?;
    let mut chain = vec![cs[s..e].iter().collect::<String>()];
    let mut at = s;
    while chain.len() < 3 && at >= 2 && cs[at - 1] == '.' && is_ident(cs[at - 2]) {
        let end = at - 1;
        let mut b = end;
        while b > 0 && is_ident(cs[b - 1]) {
            b -= 1;
        }
        chain.insert(0, cs[b..end].iter().collect());
        at = b;
    }
    Some((chain, s, e))
}

/// First whole-word occurrence of `word` in `line` at or after char `from`.
pub fn find_word(line: &str, word: &str, from: usize) -> Option<usize> {
    let cs: Vec<char> = line.chars().collect();
    let w: Vec<char> = word.chars().collect();
    if w.is_empty() || w.len() > cs.len() {
        return None;
    }
    (from..=cs.len() - w.len()).find(|&i| cs[i..i + w.len()] == w[..] && (i == 0 || !is_ident(cs[i - 1])) && (i + w.len() == cs.len() || !is_ident(cs[i + w.len()])))
}

/// Length in chars of the token starting at char `ci`.
pub fn token_len(line: &str, ci: usize) -> usize {
    let cs: Vec<char> = line.chars().collect();
    let Some(&c) = cs.get(ci) else { return 0 };
    if is_ident(c) {
        return cs[ci..].iter().take_while(|c| is_ident(**c)).count();
    }
    if c == '"' {
        let mut i = ci + 1;
        while i < cs.len() && cs[i] != '"' {
            i += if cs[i] == '\\' { 2 } else { 1 };
        }
        return (i + 1).min(cs.len()) - ci;
    }
    let two: String = cs[ci..cs.len().min(ci + 2)].iter().collect();
    if ["->", "=>", "==", "!=", "<=", ">=", "&&", "||"].contains(&two.as_str()) {
        2
    } else {
        1
    }
}

pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    let bytes = rest.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(b) = u8::from_str_radix(&rest[i + 1..i + 3], 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    Some(PathBuf::from(String::from_utf8(out).ok()?))
}

pub fn path_to_uri(p: &Path) -> String {
    let mut s = String::from("file://");
    for b in p.to_string_lossy().bytes() {
        if b.is_ascii_alphanumeric() || b"/-_.~".contains(&b) {
            s.push(b as char);
        } else {
            s.push_str(&format!("%{b:02X}"));
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chains_and_words() {
        let l = "    let c = cfg.Level.High(n)";
        assert_eq!(chain_at(l, 17).unwrap().0, ["cfg", "Level"]);
        assert_eq!(chain_at(l, 23).unwrap().0, ["cfg", "Level", "High"]);
        assert_eq!(chain_at(l, 13).unwrap().0, ["cfg"]);
        assert_eq!(find_word("fn helper(helper2: Int)", "helper", 0), Some(3));
        assert_eq!(token_len("x \"ab\\\"c\" y", 2), 7);
    }

    #[test]
    fn utf16_columns() {
        let l = "a\u{1F600}b";
        assert_eq!(char_to_utf16(l, 2), 3);
        assert_eq!(utf16_to_char(l, 3), 2);
    }

    #[test]
    fn uris() {
        let p = PathBuf::from("/tmp/a b/ü.zal");
        assert_eq!(uri_to_path(&path_to_uri(&p)).unwrap(), p);
    }
}

/// Is char `ci` of `line` code, not inside a `//` comment or a string literal?
pub fn in_code(line: &str, ci: usize) -> bool {
    let mut in_str = false;
    let mut esc = false;
    let cs: Vec<char> = line.chars().collect();
    for (i, &c) in cs.iter().enumerate() {
        if i == ci {
            return !in_str;
        }
        if in_str {
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_str = false;
            }
        } else if c == '"' {
            in_str = true;
        } else if c == '/' && cs.get(i + 1) == Some(&'/') {
            return false;
        }
    }
    !in_str
}
