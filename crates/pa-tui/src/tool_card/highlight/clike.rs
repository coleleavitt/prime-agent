//! A C-family grammar for the languages whose lexical shape is close enough to share one
//! tokenizer: `//` and `/* */` comments, double-quoted strings with backslash escapes,
//! char or single-quoted string literals, and C-style numbers and identifiers. Each
//! language adds its keyword, type and literal words and the string forms it has (Rust raw
//! strings and lifetimes, JavaScript template literals, Go raw strings, triple-quoted text
//! blocks, C preprocessor directives). Identifiers called or declared as functions take
//! the function color, capitalized identifiers the type color, `ALL_CAPS` constants the
//! literal color.

use super::{Scope, flush_plain};

/// One language's words and string forms.
#[derive(Debug)]
pub(crate) struct CLike {
    keywords: &'static [&'static str],
    types: &'static [&'static str],
    literals: &'static [&'static str],
    /// Keywords whose next identifier is a declared function's name.
    function_keywords: &'static [&'static str],
    /// `'...'` is a string (JavaScript); otherwise it is a char literal.
    single_quote_strings: bool,
    /// `"..."` may run across lines (Rust); otherwise it ends at the line.
    multiline_strings: bool,
    /// `` `...` `` is a string across lines; `Some(true)` when backslash escapes apply.
    backtick: Option<bool>,
    /// `"""..."""` text blocks.
    triple_quotes: bool,
    /// Rust: `r#"..."#`/`b"..."` strings, `'a` lifetimes, `name!` macros.
    rust: bool,
    /// `#include`-style directives at a line start.
    hash_directives: bool,
    /// `$` is an identifier character (JavaScript).
    dollar_idents: bool,
}

const RUST: CLike = CLike {
    keywords: &[
        "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum",
        "extern", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut",
        "pub", "ref", "return", "static", "struct", "super", "trait", "type", "union", "unsafe",
        "use", "where", "while", "yield",
    ],
    types: &[
        "bool", "char", "f32", "f64", "i8", "i16", "i32", "i64", "i128", "isize", "str", "u8",
        "u16", "u32", "u64", "u128", "usize",
    ],
    literals: &["false", "true", "self", "Self", "None", "Some", "Ok", "Err"],
    function_keywords: &["fn"],
    single_quote_strings: false,
    multiline_strings: true,
    backtick: None,
    triple_quotes: false,
    rust: true,
    hash_directives: false,
    dollar_idents: false,
};

const JAVASCRIPT: CLike = CLike {
    keywords: &[
        "abstract",
        "as",
        "async",
        "await",
        "break",
        "case",
        "catch",
        "class",
        "const",
        "continue",
        "debugger",
        "declare",
        "default",
        "delete",
        "do",
        "else",
        "enum",
        "export",
        "extends",
        "finally",
        "for",
        "from",
        "function",
        "get",
        "if",
        "implements",
        "import",
        "in",
        "instanceof",
        "interface",
        "keyof",
        "let",
        "namespace",
        "new",
        "of",
        "private",
        "protected",
        "public",
        "readonly",
        "return",
        "satisfies",
        "set",
        "static",
        "switch",
        "throw",
        "try",
        "type",
        "typeof",
        "var",
        "void",
        "while",
        "with",
        "yield",
    ],
    types: &[
        "any", "bigint", "boolean", "never", "number", "object", "string", "symbol", "unknown",
    ],
    literals: &[
        "false",
        "true",
        "null",
        "undefined",
        "this",
        "super",
        "NaN",
        "Infinity",
    ],
    function_keywords: &["function"],
    single_quote_strings: true,
    multiline_strings: false,
    backtick: Some(true),
    triple_quotes: false,
    rust: false,
    hash_directives: false,
    dollar_idents: true,
};

const GO: CLike = CLike {
    keywords: &[
        "break",
        "case",
        "chan",
        "const",
        "continue",
        "default",
        "defer",
        "else",
        "fallthrough",
        "for",
        "func",
        "go",
        "goto",
        "if",
        "import",
        "interface",
        "map",
        "package",
        "range",
        "return",
        "select",
        "struct",
        "switch",
        "type",
        "var",
    ],
    types: &[
        "any",
        "bool",
        "byte",
        "complex64",
        "complex128",
        "error",
        "float32",
        "float64",
        "int",
        "int8",
        "int16",
        "int32",
        "int64",
        "rune",
        "string",
        "uint",
        "uint8",
        "uint16",
        "uint32",
        "uint64",
        "uintptr",
    ],
    literals: &["false", "true", "nil", "iota"],
    function_keywords: &["func"],
    single_quote_strings: false,
    multiline_strings: false,
    backtick: Some(false),
    triple_quotes: false,
    rust: false,
    hash_directives: false,
    dollar_idents: false,
};

const C_CPP: CLike = CLike {
    keywords: &[
        "auto",
        "break",
        "case",
        "catch",
        "class",
        "const",
        "constexpr",
        "continue",
        "default",
        "delete",
        "do",
        "else",
        "enum",
        "explicit",
        "extern",
        "for",
        "friend",
        "goto",
        "if",
        "inline",
        "namespace",
        "new",
        "noexcept",
        "operator",
        "override",
        "private",
        "protected",
        "public",
        "register",
        "return",
        "sizeof",
        "static",
        "struct",
        "switch",
        "template",
        "throw",
        "try",
        "typedef",
        "typename",
        "union",
        "using",
        "virtual",
        "volatile",
        "while",
    ],
    types: &[
        "bool", "char", "double", "float", "int", "long", "short", "signed", "size_t", "unsigned",
        "void", "int8_t", "int16_t", "int32_t", "int64_t", "uint8_t", "uint16_t", "uint32_t",
        "uint64_t",
    ],
    literals: &["false", "true", "NULL", "nullptr", "this"],
    function_keywords: &[],
    single_quote_strings: false,
    multiline_strings: false,
    backtick: None,
    triple_quotes: false,
    rust: false,
    hash_directives: true,
    dollar_idents: false,
};

const JAVA: CLike = CLike {
    keywords: &[
        "abstract",
        "assert",
        "break",
        "case",
        "catch",
        "class",
        "continue",
        "default",
        "do",
        "else",
        "enum",
        "extends",
        "final",
        "finally",
        "for",
        "if",
        "implements",
        "import",
        "instanceof",
        "interface",
        "native",
        "new",
        "package",
        "private",
        "protected",
        "public",
        "record",
        "return",
        "static",
        "switch",
        "synchronized",
        "throw",
        "throws",
        "try",
        "var",
        "volatile",
        "while",
        "yield",
    ],
    types: &[
        "boolean", "byte", "char", "double", "float", "int", "long", "short", "void",
    ],
    literals: &["false", "true", "null", "this", "super"],
    function_keywords: &[],
    single_quote_strings: false,
    multiline_strings: false,
    backtick: None,
    triple_quotes: true,
    rust: false,
    hash_directives: false,
    dollar_idents: false,
};

const KOTLIN: CLike = CLike {
    keywords: &[
        "as",
        "break",
        "by",
        "class",
        "companion",
        "continue",
        "data",
        "do",
        "else",
        "enum",
        "for",
        "fun",
        "if",
        "import",
        "in",
        "interface",
        "internal",
        "is",
        "lateinit",
        "object",
        "open",
        "override",
        "package",
        "private",
        "protected",
        "public",
        "return",
        "sealed",
        "suspend",
        "throw",
        "try",
        "typealias",
        "val",
        "var",
        "when",
        "while",
    ],
    types: &[],
    literals: &["false", "true", "null", "this", "super"],
    function_keywords: &["fun"],
    single_quote_strings: false,
    multiline_strings: false,
    backtick: None,
    triple_quotes: true,
    rust: false,
    hash_directives: false,
    dollar_idents: false,
};

const SWIFT: CLike = CLike {
    keywords: &[
        "as",
        "associatedtype",
        "async",
        "await",
        "break",
        "case",
        "catch",
        "class",
        "continue",
        "default",
        "defer",
        "do",
        "else",
        "enum",
        "extension",
        "fileprivate",
        "for",
        "func",
        "guard",
        "if",
        "import",
        "in",
        "init",
        "inout",
        "internal",
        "is",
        "let",
        "mutating",
        "open",
        "private",
        "protocol",
        "public",
        "repeat",
        "return",
        "some",
        "static",
        "struct",
        "subscript",
        "switch",
        "throw",
        "throws",
        "try",
        "typealias",
        "var",
        "where",
        "while",
    ],
    types: &[],
    literals: &["false", "true", "nil", "self", "Self", "super"],
    function_keywords: &["func"],
    single_quote_strings: false,
    multiline_strings: false,
    backtick: None,
    triple_quotes: true,
    rust: false,
    hash_directives: false,
    dollar_idents: false,
};

const CSHARP: CLike = CLike {
    keywords: &[
        "abstract",
        "as",
        "async",
        "await",
        "base",
        "break",
        "case",
        "catch",
        "class",
        "const",
        "continue",
        "default",
        "delegate",
        "do",
        "else",
        "enum",
        "event",
        "explicit",
        "extern",
        "finally",
        "fixed",
        "for",
        "foreach",
        "get",
        "if",
        "implicit",
        "in",
        "init",
        "interface",
        "internal",
        "is",
        "lock",
        "namespace",
        "new",
        "operator",
        "out",
        "override",
        "params",
        "private",
        "protected",
        "public",
        "readonly",
        "record",
        "ref",
        "return",
        "sealed",
        "set",
        "sizeof",
        "static",
        "struct",
        "switch",
        "throw",
        "try",
        "typeof",
        "using",
        "var",
        "virtual",
        "volatile",
        "where",
        "while",
        "yield",
    ],
    types: &[
        "bool", "byte", "char", "decimal", "double", "dynamic", "float", "int", "long", "object",
        "sbyte", "short", "string", "uint", "ulong", "ushort", "void",
    ],
    literals: &["false", "true", "null", "this"],
    function_keywords: &[],
    single_quote_strings: false,
    multiline_strings: false,
    backtick: None,
    triple_quotes: true,
    rust: false,
    hash_directives: true,
    dollar_idents: false,
};

/// The grammar for a lowercased file extension.
pub(super) fn for_extension(ext: &str) -> Option<&'static CLike> {
    Some(match ext {
        "rs" => &RUST,
        "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts" => &JAVASCRIPT,
        "go" => &GO,
        "c" | "h" | "cc" | "cpp" | "cxx" | "hh" | "hpp" | "hxx" => &C_CPP,
        "java" => &JAVA,
        "kt" | "kts" => &KOTLIN,
        "swift" => &SWIFT,
        "cs" => &CSHARP,
        _ => return None,
    })
}

impl CLike {
    fn ident_start(&self, ch: char) -> bool {
        ch.is_ascii_alphabetic() || ch == '_' || (self.dollar_idents && ch == '$')
    }

    fn ident_char(&self, ch: char) -> bool {
        ch.is_ascii_alphanumeric() || ch == '_' || (self.dollar_idents && ch == '$')
    }

    fn word_len(&self, rest: &str) -> usize {
        rest.char_indices()
            .find(|(_, c)| !self.ident_char(*c))
            .map_or(rest.len(), |(idx, _)| idx)
    }
}

/// The token stream: comments, strings, numbers, and word scopes.
pub(super) fn tokenize(code: &str, lang: &CLike) -> Vec<(String, Scope)> {
    let mut tokens: Vec<(String, Scope)> = Vec::new();
    let mut plain = String::new();
    // The previous word was a function keyword: the next identifier is its name.
    let mut declares_function = false;
    let mut i = 0usize;
    while i < code.len() {
        let rest = &code[i..];
        let ch = rest.chars().next().expect("char boundary");
        let token = if rest.starts_with("//") {
            Some((rest.find('\n').unwrap_or(rest.len()), Scope::Comment))
        } else if let Some(body) = rest.strip_prefix("/*") {
            Some((
                body.find("*/").map_or(rest.len(), |n| n + 4),
                Scope::Comment,
            ))
        } else if lang.hash_directives && ch == '#' && at_line_start(code, i) {
            let after = rest[1..].len() - rest[1..].trim_start_matches([' ', '\t']).len();
            Some((
                1 + after + lang.word_len(&rest[1 + after..]),
                Scope::Keyword,
            ))
        } else if let Some(len) = string_at(rest, lang) {
            Some((len, Scope::String))
        } else if ch.is_ascii_digit() {
            Some((number_len(rest), Scope::Number))
        } else if lang.rust && ch == '\'' {
            lifetime_len(rest, lang).map(|len| (len, Scope::Keyword))
        } else {
            None
        };
        if let Some((len, scope)) = token {
            flush_plain(&mut plain, &mut tokens);
            tokens.push((rest[..len].to_string(), scope));
            i += len;
            continue;
        }
        if lang.ident_start(ch) {
            let len = lang.word_len(rest);
            let word = &rest[..len];
            let scope = word_scope(word, &rest[len..], lang, declares_function);
            declares_function = lang.function_keywords.contains(&word);
            match scope {
                Scope::Plain => plain.push_str(word),
                scope => {
                    flush_plain(&mut plain, &mut tokens);
                    tokens.push((word.to_string(), scope));
                }
            }
            i += len;
            continue;
        }
        if !ch.is_whitespace() {
            declares_function = false;
        }
        plain.push(ch);
        i += ch.len_utf8();
    }
    flush_plain(&mut plain, &mut tokens);
    tokens
}

fn at_line_start(code: &str, i: usize) -> bool {
    code[..i]
        .rsplit('\n')
        .next()
        .is_some_and(|before| before.trim().is_empty())
}

/// The scope of an identifier, given the text after it.
fn word_scope(word: &str, after: &str, lang: &CLike, declares_function: bool) -> Scope {
    if lang.keywords.contains(&word) {
        return Scope::Keyword;
    }
    if lang.literals.contains(&word) {
        return Scope::Literal;
    }
    if lang.types.contains(&word) {
        return Scope::Type;
    }
    let called = after.starts_with('(')
        || (lang.rust
            && after
                .strip_prefix('!')
                .is_some_and(|rest| rest.starts_with(['(', '[', '{'])));
    if declares_function || called {
        return Scope::Title;
    }
    let mut letters = word.chars().filter(char::is_ascii_alphabetic);
    match letters.next() {
        Some(first) if first.is_ascii_uppercase() => {
            if word.chars().any(|c| c.is_ascii_lowercase()) {
                Scope::Type
            } else if word.len() > 1 {
                Scope::Literal
            } else {
                Scope::Type
            }
        }
        _ => Scope::Plain,
    }
}

/// A string literal's byte length at the start of `rest`.
fn string_at(rest: &str, lang: &CLike) -> Option<usize> {
    if lang.triple_quotes && rest.starts_with("\"\"\"") {
        return Some(rest[3..].find("\"\"\"").map_or(rest.len(), |n| n + 6));
    }
    if lang.rust
        && let Some(len) = rust_prefixed_string(rest)
    {
        return Some(len);
    }
    let first = rest.chars().next()?;
    match first {
        '"' => Some(quoted_len(rest, '"', lang.multiline_strings, true)),
        '\'' if lang.single_quote_strings => Some(quoted_len(rest, '\'', false, true)),
        '\'' => char_literal_len(rest),
        '`' => lang
            .backtick
            .map(|escapes| quoted_len(rest, '`', true, escapes)),
        _ => None,
    }
}

/// A quoted literal opened by `quote` at the start of `rest`: up to the closing quote,
/// or (unterminated) to the end of the line, or of the text when it may span lines.
fn quoted_len(rest: &str, quote: char, multiline: bool, escapes: bool) -> usize {
    let mut chars = rest.char_indices().skip(1);
    while let Some((idx, ch)) = chars.next() {
        if escapes && ch == '\\' {
            if let Some((_, escaped)) = chars.next()
                && escaped == '\n'
                && !multiline
            {
                return idx + 1;
            }
            continue;
        }
        if ch == quote {
            return idx + ch.len_utf8();
        }
        if ch == '\n' && !multiline {
            return idx;
        }
    }
    rest.len()
}

/// `'x'` or an escape like `'\n'` / `'\u{1F600}'`, on one line.
fn char_literal_len(rest: &str) -> Option<usize> {
    let mut chars = rest.char_indices().skip(1);
    let (_, first) = chars.next()?;
    if first == '\n' || first == '\'' {
        return None;
    }
    if first != '\\' {
        let (idx, close) = chars.next()?;
        return (close == '\'').then_some(idx + 1);
    }
    for (idx, ch) in chars.take(12) {
        match ch {
            '\'' if idx > 2 => return Some(idx + 1),
            '\n' => return None,
            _ => {}
        }
    }
    None
}

/// Rust's `'a` lifetime or loop label.
fn lifetime_len(rest: &str, lang: &CLike) -> Option<usize> {
    let after = &rest[1..];
    let first = after.chars().next()?;
    lang.ident_start(first).then(|| 1 + lang.word_len(after))
}

/// Rust's `b"..."`, `b'x'`, `r"..."`, `r#"..."#` and `br#"..."#` strings.
fn rust_prefixed_string(rest: &str) -> Option<usize> {
    let body = rest
        .strip_prefix("br")
        .or_else(|| rest.strip_prefix('r'))
        .map(|body| (body, true))
        .or_else(|| rest.strip_prefix('b').map(|body| (body, false)));
    let (body, raw) = body?;
    let prefix = rest.len() - body.len();
    if !raw {
        return match body.chars().next()? {
            '"' => Some(prefix + quoted_len(body, '"', true, true)),
            '\'' => char_literal_len(body).map(|len| prefix + len),
            _ => None,
        };
    }
    let hashes = body.len() - body.trim_start_matches('#').len();
    let open = body[hashes..].strip_prefix('"')?;
    let closing = format!("\"{}", "#".repeat(hashes));
    let end = open
        .find(&closing)
        .map_or(open.len(), |n| n + closing.len());
    Some(prefix + hashes + 1 + end)
}

/// A number's byte length: digits, radix prefixes, suffixes and separators as one word,
/// plus a fractional part and a signed exponent.
fn number_len(rest: &str) -> usize {
    let bytes = rest.as_bytes();
    let mut end = 0usize;
    loop {
        while bytes
            .get(end)
            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
        {
            end += 1;
        }
        let next_is_digit = |at: usize| bytes.get(at).is_some_and(u8::is_ascii_digit);
        if bytes.get(end) == Some(&b'.') && next_is_digit(end + 1) {
            end += 1;
            continue;
        }
        let hex = bytes.get(1).is_some_and(|b| matches!(b, b'x' | b'X'));
        if !hex
            && matches!(bytes.get(end.wrapping_sub(1)), Some(b'e' | b'E'))
            && matches!(bytes.get(end), Some(b'+' | b'-'))
            && next_is_digit(end + 1)
        {
            end += 1;
            continue;
        }
        return end;
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn rust(code: &str) -> Vec<(String, Scope)> {
        tokenize(code, &RUST)
    }

    fn has(tokens: &[(String, Scope)], text: &str, scope: Scope) -> bool {
        tokens.contains(&(text.to_string(), scope))
    }

    #[test]
    fn rust_words_strings_and_numbers() {
        let toks = rust(
            "pub fn main() -> Result<u8, Err> { let x = 0x1F + 1.5e-3; println!(\"hi {x}\"); }",
        );
        assert!(has(&toks, "pub", Scope::Keyword));
        assert!(has(&toks, "fn", Scope::Keyword));
        assert!(has(&toks, "main", Scope::Title));
        assert!(has(&toks, "Result", Scope::Type));
        assert!(has(&toks, "u8", Scope::Type));
        assert!(has(&toks, "0x1F", Scope::Number));
        assert!(has(&toks, "1.5e-3", Scope::Number));
        assert!(has(&toks, "println", Scope::Title));
        assert!(has(&toks, "\"hi {x}\"", Scope::String));
        assert!(
            has(&toks, "x", Scope::Plain)
                || toks
                    .iter()
                    .any(|(t, s)| t.contains('x') && *s == Scope::Plain)
        );
    }

    #[test]
    fn rust_lifetimes_chars_and_raw_strings() {
        let toks =
            rust("fn f<'a>(c: char) { let q = '\\''; let r = r#\"a \"b\" c\"#; let s = b\"x\"; }");
        assert!(has(&toks, "'a", Scope::Keyword));
        assert!(has(&toks, "'\\''", Scope::String));
        assert!(has(&toks, "r#\"a \"b\" c\"#", Scope::String));
        assert!(has(&toks, "b\"x\"", Scope::String));
        // A range is not a float.
        let range = rust("0..10");
        assert!(has(&range, "0", Scope::Number));
        assert!(has(&range, "10", Scope::Number));
    }

    #[test]
    fn block_comment_spans_lines() {
        let toks = rust("a /* one\ntwo */ b // tail\nc");
        assert!(has(&toks, "/* one\ntwo */", Scope::Comment));
        assert!(has(&toks, "// tail", Scope::Comment));
    }

    #[test]
    fn javascript_quotes_templates_and_dollar_idents() {
        let toks = tokenize("const $el = `a\n${b}` + 'c' + null;", &JAVASCRIPT);
        assert!(has(&toks, "const", Scope::Keyword));
        assert!(has(&toks, "`a\n${b}`", Scope::String));
        assert!(has(&toks, "'c'", Scope::String));
        assert!(has(&toks, "null", Scope::Literal));
        assert!(
            toks.iter()
                .any(|(t, s)| t.contains("$el") && *s == Scope::Plain)
        );
    }

    #[test]
    fn c_directives_and_unterminated_strings_stop_at_the_line() {
        let toks = tokenize("#include <stdio.h>\nchar *s = \"open\nint x;", &C_CPP);
        assert!(has(&toks, "#include", Scope::Keyword));
        assert!(has(&toks, "\"open", Scope::String));
        assert!(has(&toks, "int", Scope::Type));
    }

    #[test]
    fn extensions_pick_grammars() {
        assert!(for_extension("rs").is_some_and(|lang| lang.rust));
        assert!(for_extension("tsx").is_some_and(|lang| lang.dollar_idents));
        assert!(for_extension("md").is_none());
    }

    fn fragment() -> impl Strategy<Value = String> {
        prop_oneof![
            3 => prop::sample::select(vec![
                "'", "\"", "\"\"\"", "`", "\\", "r", "b", "br", "r#", "#", "/*", "*/", "//",
                "0", "0x", "1e", "+", ".", "fn ", "x", "(", "!", "\n", " ", "é", "界", "\u{1f980}",
            ])
            .prop_map(str::to_string),
            1 => any::<char>().prop_map(String::from),
        ]
    }

    proptest! {
        #[test]
        fn tokenize_is_lossless_and_never_panics(parts in prop::collection::vec(fragment(), 0..24)) {
            let code = parts.concat();
            for lang in [&RUST, &JAVASCRIPT, &GO, &C_CPP, &JAVA, &KOTLIN, &SWIFT, &CSHARP] {
                let joined: String = tokenize(&code, lang).into_iter().map(|(text, _)| text).collect();
                prop_assert_eq!(&joined, &code);
            }
        }
    }
}
