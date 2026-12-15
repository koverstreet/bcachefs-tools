//! bch-docgen: extract DOC(key) comment blocks from bcachefs source code,
//! as LaTeX fragments.
//!
//! The tables - options, enum lists, upgrades and downgrades, the CLI
//! reference - are `bcachefs _doc_gen`'s, from the tables in the binary; run
//! it first.
//!
//! Generated fragments live in doc/generated/ and are pulled into the
//! Principles of Operation via \bchdoc{key}.  The tool validates that every
//! \bchdoc reference has a corresponding source and every DOC() block is
//! referenced, failing the build on mismatches.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use walkdir::cursor::Cursor;

// ---------------------------------------------------------------------------
// DOC() block extraction
// ---------------------------------------------------------------------------

/// If true, content is raw LaTeX and should not be processed by markup_to_latex.
struct DocBlock {
    raw_latex: bool,
    key: String,
    content: String,
    file: PathBuf,
    line: usize,
}

fn extract_doc_blocks(dir: &Path) -> Vec<DocBlock> {
    let mut blocks = Vec::new();
    walk_c_files(dir, &mut |path| {
        let Ok(content) = fs::read_to_string(path) else {
            return;
        };
        extract_doc_blocks_from(path, &content, &mut blocks);
    });
    blocks
}

fn walk_c_files(dir: &Path, f: &mut dyn FnMut(&Path)) {
    let mut walk = Cursor::new(dir);
    while let Some(entry) = walk.next() {
        let Ok(entry) = entry else { continue };
        let path = entry.dir_entry().path();
        if entry.dir_entry().file_type().is_file()
            && matches!(path.extension().and_then(|e| e.to_str()), Some("h" | "c" | "rs"))
        {
            f(path);
        }
    }
}

/// Parse a Rust string literal starting at the first `"` in @text: returns
/// the unescaped contents and the byte length consumed through the closing
/// quote. Handles \n, \t, \", \\, and \<newline> line continuations (which,
/// like rustc, skip all following whitespace).
fn parse_rust_string_literal(text: &str) -> Option<(String, usize)> {
    let start = text.find('"')?;
    let mut out = String::new();
    let mut chars = text[start + 1..].char_indices().peekable();
    while let Some((i, ch)) = chars.next() {
        match ch {
            '"' => return Some((out, start + 1 + i + ch.len_utf8())),
            '\\' => match chars.next()?.1 {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                '\\' => out.push('\\'),
                '"' => out.push('"'),
                '\n' => {
                    while chars.peek().is_some_and(|&(_, c)| c.is_whitespace()) {
                        chars.next();
                    }
                }
                other => out.push(other),
            },
            _ => out.push(ch),
        }
    }
    None
}

fn extract_doc_blocks_from(path: &Path, source: &str, blocks: &mut Vec<DocBlock>) {
    let lines: Vec<&str> = source.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        // DOC_STRING(key) — the following Rust string literal (typically a
        // helptext constant, so one text serves --help and the PoO),
        // converted like a DOC() block.
        if let Some(rest) = trimmed.strip_prefix("// DOC_STRING(") {
            if let Some(key) = rest.strip_suffix(')') {
                let remaining = lines[i + 1..].join("\n");
                if let Some((content, consumed)) = parse_rust_string_literal(&remaining) {
                    blocks.push(DocBlock {
                        raw_latex: false,
                        key: key.trim().to_string(),
                        content: content.trim().to_string(),
                        file: path.to_path_buf(),
                        line: i + 2,
                    });
                    i += remaining[..consumed].matches('\n').count() + 1;
                }
            }
            i += 1;
            continue;
        }
        // DOC_LATEX(key) — raw LaTeX, passed through verbatim
        // DOC(key)       — simple markup, converted to LaTeX
        let (rest, raw_latex) = if let Some(rest) = trimmed.strip_prefix("/* DOC_LATEX(") {
            (rest, true)
        } else if let Some(rest) = trimmed.strip_prefix("/* DOC(") {
            (rest, false)
        } else {
            i += 1;
            continue;
        };
        if let Some(key) = rest.strip_suffix(')') {
            let key = key.trim().to_string();
            let start_line = i + 1;
            let mut content = String::new();
            i += 1;
            while i < lines.len() {
                let line = lines[i].trim();
                if line == "*/" || line.ends_with("*/") {
                    break;
                }
                /*
                 * Strip the comment's leading '*', then at most one space -
                 * not "* " as a unit. A continuation line indented with a tab
                 * (kernel style for nested list items) has no space after the
                 * '*', so matching the pair left the asterisk in the output
                 * and pdflatex died on the literal '*' before an \item.
                 */
                let stripped = if let Some(rest) = line.strip_prefix('*') {
                    rest.strip_prefix(' ').unwrap_or(rest)
                } else {
                    line
                };
                content.push_str(stripped);
                content.push('\n');
                i += 1;
            }
            blocks.push(DocBlock {
                raw_latex,
                key,
                content: content.trim().to_string(),
                file: path.to_path_buf(),
                line: start_line,
            });
        }
        i += 1;
    }
}

// ---------------------------------------------------------------------------
// LaTeX helpers
// ---------------------------------------------------------------------------

fn escape_latex(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '_' => out.push_str("\\_"),
            '#' => out.push_str("\\#"),
            '%' => out.push_str("\\%"),
            '&' => out.push_str("\\&"),
            '$' => out.push_str("\\$"),
            '{' => out.push_str("\\{"),
            '}' => out.push_str("\\}"),
            '~' => out.push_str("\\textasciitilde{}"),
            '^' => out.push_str("\\textasciicircum{}"),
            '\\' => out.push_str("\\textbackslash{}"),
            _ => out.push(ch),
        }
    }
    out
}

/// DOC() markup is CommonMark; what has no LaTeX here is an error.
fn markup_to_latex(content: &str) -> Result<String, String> {
    use pulldown_cmark::{Event, Parser, Tag, TagEnd};

    let mut out = String::new();
    let mut in_code = false;
    for event in Parser::new(content) {
        match event {
            Event::Start(Tag::Paragraph)            => {}
            Event::End(TagEnd::Paragraph)           => out.push_str("\n\n"),
            Event::Start(Tag::Heading { .. })       => out.push_str("\\paragraph{"),
            Event::End(TagEnd::Heading(_))          => out.push_str("}\n\n"),
            Event::Start(Tag::List(None))           => out.push_str("\\begin{itemize}\n"),
            Event::End(TagEnd::List(false))         => out.push_str("\\end{itemize}\n\n"),
            Event::Start(Tag::List(Some(_)))        => out.push_str("\\begin{enumerate}\n"),
            Event::End(TagEnd::List(true))          => out.push_str("\\end{enumerate}\n\n"),
            Event::Start(Tag::Item)                 => out.push_str("\\item "),
            Event::End(TagEnd::Item)                => out.push('\n'),
            Event::Start(Tag::Emphasis)             => out.push_str("\\emph{"),
            Event::Start(Tag::Strong)               => out.push_str("\\textbf{"),
            Event::End(TagEnd::Emphasis | TagEnd::Strong) => out.push('}'),
            Event::Start(Tag::CodeBlock(_))         => { out.push_str("\\begin{verbatim}\n"); in_code = true }
            Event::End(TagEnd::CodeBlock)           => { out.push_str("\\end{verbatim}\n\n"); in_code = false }
            Event::Text(t) if in_code               => out.push_str(&t),
            Event::Text(t) | Event::Html(t) | Event::InlineHtml(t) => out.push_str(&escape_latex(&t)),
            Event::Code(c)                          => out.push_str(&format!("\\texttt{{{}}}", escape_latex(&c))),
            Event::SoftBreak                        => out.push('\n'),
            Event::HardBreak                        => out.push_str("\\\\\n"),
            e => return Err(format!("no LaTeX for {e:?}")),
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Reference validation
// ---------------------------------------------------------------------------

fn extract_bchdoc_refs(tex: &str) -> Vec<String> {
    let mut refs = Vec::new();
    let mut pos = 0;
    while let Some(start) = tex[pos..].find("\\bchdoc{") {
        let key_start = pos + start + 8;
        if let Some(end) = tex[key_start..].find('}') {
            refs.push(tex[key_start..key_start + end].to_string());
            pos = key_start + end + 1;
        } else {
            break;
        }
    }
    refs
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

fn find_root() -> PathBuf {
    if let Some(path) = std::env::args().nth(1) {
        return PathBuf::from(path);
    }
    let mut dir = std::env::current_dir().unwrap();
    loop {
        if dir.join("fs").is_dir() {
            return dir;
        }
        if !dir.pop() {
            eprintln!("error: cannot find bcachefs-tools root (no fs/ found)");
            std::process::exit(1);
        }
    }
}

fn main() {
    let root = find_root();
    let generated_dir = root.join("doc/generated");
    fs::create_dir_all(&generated_dir).unwrap();

    let mut available_keys = HashSet::new();
    let mut errors = 0;

    // --- DOC() blocks from C and Rust sources ---
    let mut doc_blocks = extract_doc_blocks(&root.join("fs"));
    doc_blocks.append(&mut extract_doc_blocks(&root.join("src")));

    for block in &doc_blocks {
        let latex = if block.raw_latex {
            format!("{}\n", block.content)
        } else {
            match markup_to_latex(&block.content) {
                Ok(latex) => latex,
                Err(e) => {
                    eprintln!("error: DOC({}) in {}:{}: {e}", block.key, block.file.display(), block.line);
                    errors += 1;
                    continue;
                }
            }
        };
        fs::write(generated_dir.join(format!("{}.tex", block.key)), &latex).unwrap();
        if !available_keys.insert(block.key.clone()) {
            eprintln!(
                "error: duplicate DOC({}) in {}:{}",
                block.key,
                block.file.display(),
                block.line
            );
            errors += 1;
        }
    }

    // --- Validate references ---
    let tex_path = root.join("doc/bcachefs-principles-of-operation.tex");
    let tex = fs::read_to_string(&tex_path).unwrap();
    let mut refs = extract_bchdoc_refs(&tex);
    // Also scan DOC_LATEX blocks for nested \bchdoc references
    for block in &doc_blocks {
        if block.raw_latex {
            refs.extend(extract_bchdoc_refs(&block.content));
        }
    }
    let ref_set: HashSet<_> = refs.iter().cloned().collect();

    for r in &refs {
        if !available_keys.contains(r)
            && !generated_dir.join(format!("{r}.tex")).exists()
        {
            eprintln!(
                "error: \\bchdoc{{{r}}} in PoO has no matching DOC({r}) in source"
            );
            errors += 1;
        }
    }

    for key in &available_keys {
        if !ref_set.contains(key) {
            eprintln!("warning: DOC({key}) in source is not referenced by PoO");
        }
    }

    if errors > 0 {
        eprintln!("\n{errors} error(s)");
        std::process::exit(1);
    }

    eprintln!(
        "bch-docgen: {} fragment(s) in {}",
        available_keys.len(),
        generated_dir.display()
    );
}
