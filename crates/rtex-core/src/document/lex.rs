//! Source-text helpers for segmentation: comments, verbatim, commands, environments.

/// Strip an unescaped `%` comment from a source line.
pub fn strip_comment(line: &str) -> &str {
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' {
            i += 2;
            continue;
        }
        if b[i] == b'%' {
            return &line[..i];
        }
        i += 1;
    }
    line
}

/// Does TeX read the body of environment `name` verbatim (`verbatim`, `Verbatim`,
/// `lstlisting`, `minted`, `comment`, `luacode*`, `filecontents` …), so that a `\begin{document}`
/// or a `%` in it is text?
pub(crate) fn is_verbatim_env(name: &str) -> bool {
    let n = name.trim_end_matches('*').to_ascii_lowercase();
    n == "comment"
        || n == "alltt"
        || ["verbatim", "listing", "minted", "luacode", "filecontents"]
            .iter()
            .any(|p| n.contains(p))
}

/// Recognize explicit math delimiters at a source boundary. TeX itself decides
/// whether the inserted character is accepted and reaches the typeset math list.
pub(crate) fn in_math_at(source: &str, offset: usize) -> bool {
    let mut math = Vec::new();
    let mut depth = 0usize;
    let mut at = 0;
    while at < offset {
        let rest = &source[at..];
        let ch = rest.chars().next().unwrap();
        let mut len = ch.len_utf8();
        let (mut opener, mut closer) = (None, None);
        match ch {
            '%' => len = rest.find('\n').unwrap_or(rest.len()),
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                math.retain(|&(_, d)| d <= depth);
            }
            '$' => {
                if rest.starts_with("$$") && math.last() != Some(&("$", depth)) {
                    len = 2;
                }
                let delimiter = &rest[..len];
                opener = Some(delimiter);
                closer = Some(delimiter);
            }
            '\\' => {
                let tail = &rest[1..];
                let word_len = tail.bytes().take_while(u8::is_ascii_alphabetic).count();
                if word_len == 0 {
                    len += tail.chars().next().map_or(0, char::len_utf8);
                    match &rest[..len] {
                        "\\(" => opener = Some("\\)"),
                        "\\[" => opener = Some("\\]"),
                        "\\)" | "\\]" => closer = Some(&rest[..len]),
                        _ => {}
                    }
                } else {
                    len += word_len;
                    let word = &rest[1..len];
                    let arg = rest[len..].trim_start_matches([' ', '\t', '\r', '\n']);
                    if word == "verb" {
                        len += usize::from(rest[len..].starts_with('*'));
                        let arg = rest[len..].split('\n').next().unwrap();
                        if let Some(delim) = arg.chars().next() {
                            let body = delim.len_utf8();
                            len += arg[body..].find(delim).map_or(arg.len(), |i| i + 2 * body);
                        }
                    } else if matches!(word, "begin" | "end") {
                        if let Some((name, after)) =
                            arg.strip_prefix('{').and_then(|s| s.split_once('}'))
                        {
                            len = rest.len() - after.len();
                            if word == "begin" && is_verbatim_env(name) {
                                let end = format!("\\end{{{name}}}");
                                len += after.find(&end).map_or(after.len(), |i| i + end.len());
                            } else if matches!(
                                name.trim_end_matches('*'),
                                "math"
                                    | "displaymath"
                                    | "equation"
                                    | "eqnarray"
                                    | "align"
                                    | "alignat"
                                    | "aligned"
                                    | "alignedat"
                                    | "gather"
                                    | "gathered"
                                    | "multline"
                                    | "multlined"
                                    | "flalign"
                                    | "split"
                                    | "cases"
                                    | "dcases"
                                    | "rcases"
                                    | "drcases"
                                    | "matrix"
                                    | "pmatrix"
                                    | "bmatrix"
                                    | "Bmatrix"
                                    | "vmatrix"
                                    | "Vmatrix"
                                    | "smallmatrix"
                            ) {
                                if word == "begin" {
                                    opener = Some(name);
                                } else {
                                    closer = Some(name);
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        if at + len > offset {
            return !math.is_empty() || opener.is_some();
        }
        if closer.is_some_and(|end| math.last() == Some(&(end, depth))) {
            math.pop();
        } else if let Some(start) = opener {
            math.push((start, depth));
        }
        at += len;
    }
    !math.is_empty()
}

/// `line` with the argument of every `\verb<c>…<c>` (and `\verb*`) blanked, delimiters
/// included, byte for byte (offsets are kept).
pub(super) fn blank_verb(line: &str) -> String {
    let mut b = line.as_bytes().to_vec();
    let mut i = 0;
    while let Some(k) = line[i..].find("\\verb") {
        let mut j = i + k + "\\verb".len();
        if j < b.len() && b[j].is_ascii_alphabetic() {
            // a longer control word (\verbatim)
            i = j;
            continue;
        }
        if j < b.len() && b[j] == b'*' {
            j += 1;
        }
        let Some(delim) = line[j..].chars().next() else {
            break;
        };
        let body = j + delim.len_utf8();
        let end = line[body..]
            .find(delim)
            .map(|e| body + e + delim.len_utf8())
            .unwrap_or(line.len());
        for x in &mut b[j..end] {
            *x = b' ';
        }
        i = end;
    }
    // only whole characters were replaced by spaces
    String::from_utf8(b).unwrap_or_else(|_| line.to_string())
}

/// Byte offset of the first `marker` (`\begin{document}`, `\end{document}`) that TeX reads as
/// a command: not in a `%` comment, a `\verb` or the body of a verbatim-like environment (a
/// chapter that shows a whole document in `verbatim`, a `\verb|\end{document}|`).
pub(crate) fn find_command(text: &str, marker: &str) -> Option<usize> {
    // the first verbatim-like `\begin{env}` in `vis`: (offset, env, length of the \begin)
    fn verbatim_begin(vis: &str) -> Option<(usize, String, usize)> {
        let mut from = 0;
        while let Some(k) = vis[from..].find("\\begin{") {
            let at = from + k;
            let name_start = at + "\\begin{".len();
            let close = vis[name_start..].find('}')?;
            let env = &vis[name_start..name_start + close];
            if is_verbatim_env(env) {
                return Some((at, env.to_string(), name_start + close + 1 - at));
            }
            from = name_start;
        }
        None
    }
    let mut verb_env: Option<String> = None;
    let mut off = 0;
    for line in text.split_inclusive('\n') {
        let start = off;
        off += line.len();
        // a cursor over the raw line: outside verbatim bodies the line is read as TeX reads it
        // (no comments, no \verb arguments); inside one only its \end{env} counts
        let mut pos = 0;
        loop {
            if let Some(env) = verb_env.take() {
                let end = format!("\\end{{{env}}}");
                match line[pos..].find(&end) {
                    Some(k) => pos += k + end.len(),
                    None => {
                        verb_env = Some(env);
                        break;
                    }
                }
            }
            let visible = blank_verb(&line[pos..]);
            let visible = strip_comment(&visible);
            let m = visible.find(marker);
            match (m, verbatim_begin(visible)) {
                (Some(mk), Some((bk, _, _))) if mk < bk => return Some(start + pos + mk),
                (Some(mk), None) => return Some(start + pos + mk),
                (_, Some((bk, env, blen))) => {
                    pos += bk + blen;
                    verb_env = Some(env);
                }
                (None, None) => break,
            }
        }
    }
    None
}
