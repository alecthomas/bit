use std::collections::HashMap;

use winnow::combinator::{alt, cut_err, delimited, opt, preceded, repeat, separated};
use winnow::error::{AddContext, ContextError, ErrMode, StrContext};
use winnow::prelude::*;
use winnow::stream::Stream;
use winnow::token::{any, take_while};

use crate::ast::*;
use crate::value::Type;

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct ParseError {
    pub message: String,
}

/// Source details retained for formatting, separate from the semantic AST.
pub(crate) struct ParsedModule<'a> {
    pub(crate) module: Module,
    pub(crate) comments: Vec<Comment<'a>>,
    pub(crate) statements: Vec<StatementSource<'a>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Comment<'a> {
    /// Byte offset from the start of the original source.
    pub(crate) offset: usize,
    pub(crate) text: &'a str,
}

pub(crate) struct StatementSource<'a> {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) expression: &'a str,
    pub(crate) param_type_explicit: bool,
    pub(crate) fields: Vec<FieldSource<'a>>,
    /// Source of each target matrix key's values expression, `None` for bare keys.
    pub(crate) matrix_keys: Vec<Option<&'a str>>,
}

pub(crate) struct FieldSource<'a> {
    pub(crate) start: usize,
    pub(crate) expression: &'a str,
}

struct ParsedTarget<'a> {
    target: Target,
    comments: Vec<Comment<'a>>,
    fields: Vec<FieldSource<'a>>,
    matrix_keys: Vec<Option<&'a str>>,
}

pub fn parse(input: &str, filename: &str) -> Result<Module, ParseError> {
    Ok(parse_with_comments(input, filename)?.module)
}

pub(crate) fn parse_with_comments<'a>(input: &'a str, filename: &str) -> Result<ParsedModule<'a>, ParseError> {
    // The inner parser captures byte offsets in Pos.line (temporarily).
    // We fix them up to real line:col after parsing.
    let mut parsed = module.parse(input).map_err(|e| {
        let message = format_parse_error(input, filename, e.offset(), e.inner());
        ParseError { message }
    })?;
    // Convert byte offsets to line:col and attach filename
    for stmt in &mut parsed.module.statements {
        let pos = match stmt {
            Statement::Import(i) => &mut i.pos,
            Statement::Target(b) => &mut b.pos,
            Statement::Let(l) => &mut l.pos,
            Statement::Param(p) => &mut p.pos,
            Statement::Group(t) => &mut t.pos,
            Statement::Output(o) => &mut o.pos,
        };
        let offset = pos.line; // byte offset stored temporarily in line
        let prefix = &input[..offset.min(input.len())];
        pos.file = filename.to_owned();
        pos.line = prefix.chars().filter(|&c| c == '\n').count() + 1;
        pos.col = prefix.len() - prefix.rfind('\n').map(|i| i + 1).unwrap_or(0) + 1;
    }
    Ok(parsed)
}

/// Parse a complete standalone expression.
pub(crate) fn parse_expr(input: &str, filename: &str) -> Result<Expr, ParseError> {
    delimited(ws, expr, ws).parse(input).map_err(|e| ParseError {
        message: format_parse_error(input, filename, e.offset(), e.inner()),
    })
}

fn format_parse_error(input: &str, filename: &str, position: usize, err: &ContextError) -> String {
    let prefix = &input[..position];
    let line = prefix.chars().filter(|&c| c == '\n').count() + 1;
    let col = prefix.len() - prefix.rfind('\n').map(|i| i + 1).unwrap_or(0) + 1;

    let source_line = input[prefix.rfind('\n').map(|i| i + 1).unwrap_or(0)..]
        .lines()
        .next()
        .unwrap_or("");

    let context = err.to_string();
    // Take the last (most specific) context line
    let detail = context
        .lines()
        .last()
        .filter(|s| !s.is_empty())
        .unwrap_or("unexpected token");
    let mut msg = format!("{filename}:{line}:{col}: {detail}");
    msg.push('\n');
    msg.push_str(&format!("  {source_line}\n"));
    msg.push_str(&format!("  {:>width$}", "^", width = col));
    msg
}

// ── Whitespace & Comments ──

/// Skip whitespace only (no comments). Used by `lex`.
fn ws(input: &mut &str) -> ModalResult<()> {
    take_while(0.., |c: char| c == ' ' || c == '\t' || c == '\r' || c == '\n')
        .void()
        .parse_next(input)
}

/// True if a `#` at the start of `input` introduces a comment.
///
/// `# ` (followed by whitespace, newline, or EOF) is a comment; `#{` opens an
/// interpolation; anything else after `#` is reserved for the language. This
/// disambiguation lets bit use both `#` for comments and `#{...}` for string
/// interpolation without collision.
fn is_comment_start(input: &str) -> bool {
    if !input.starts_with('#') {
        return false;
    }
    match input.as_bytes().get(1) {
        None => true, // `#` at EOF
        Some(b) => matches!(*b, b' ' | b'\t' | b'\n' | b'\r'),
    }
}

fn comment_line<'i>(input: &mut &'i str) -> &'i str {
    let before = *input;
    let end = before.find('\n').unwrap_or(before.len());
    *input = &before[end..];
    if input.starts_with('\n') {
        *input = &input[1..];
    }
    &before[..end]
}

/// Skip whitespace and comment lines, retaining their offsets in this slice.
fn ws_and_comments<'i>(input: &mut &'i str) -> ModalResult<Vec<Comment<'i>>> {
    let start_len = input.len();
    let mut comments = Vec::new();
    loop {
        ws(input)?;
        if is_comment_start(input) {
            let offset = start_len - input.len();
            comments.push(Comment {
                offset,
                text: comment_line(input),
            });
        } else {
            break;
        }
    }
    Ok(comments)
}

/// Skip whitespace and comments, capturing the comment block directly
/// adjacent to the following statement as a doc string. A blank line
/// between a comment block and the statement detaches it as documentation.
/// All comments remain available in the parsed source details.
fn ws_capturing_doc<'i>(input: &mut &'i str) -> (Option<String>, Vec<Comment<'i>>) {
    let start_len = input.len();
    let mut doc_lines: Vec<String> = Vec::new();
    let mut comments = Vec::new();
    let mut had_blank_line = false;
    loop {
        // Skip whitespace, tracking blank lines
        let before = *input;
        let _ =
            take_while::<_, _, ErrMode<ContextError>>(0.., |c: char| c == ' ' || c == '\t' || c == '\r' || c == '\n')
                .parse_next(input);
        if before != *input {
            let skipped = &before[..before.len() - input.len()];
            // A newline in whitespace between comments means a blank line
            // (the newline at the end of the previous comment was already consumed)
            if skipped.contains('\n') {
                had_blank_line = true;
            }
        }

        if is_comment_start(input) {
            // Blank line before this comment block — earlier lines were
            // not attached to anything, discard them
            if had_blank_line {
                doc_lines.clear();
            }
            had_blank_line = false;
            let offset = start_len - input.len();
            let text = comment_line(input);
            comments.push(Comment { offset, text });
            let line = text
                .strip_prefix("# ")
                .unwrap_or_else(|| text.strip_prefix('#').unwrap_or(text));
            doc_lines.push(line.trim_end_matches('\r').to_owned());
        } else {
            // A blank line between the final comment block and the statement
            // means the comment is not attached — discard it.
            if had_blank_line {
                doc_lines.clear();
            }
            break;
        }
    }
    if doc_lines.is_empty() {
        (None, comments)
    } else {
        (Some(doc_lines.join("\n")), comments)
    }
}

/// Consume trailing whitespace after a parser.
fn lex<'i, O>(
    mut parser: impl Parser<&'i str, O, ErrMode<ContextError>>,
) -> impl FnMut(&mut &'i str) -> ModalResult<O> {
    move |input| {
        let o = parser.parse_next(input)?;
        ws(input)?;
        Ok(o)
    }
}

// ── Identifiers ──

fn ident_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_'
}

fn ident_cont(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

fn ident<'i>(input: &mut &'i str) -> ModalResult<&'i str> {
    take_while(1.., ident_cont)
        .verify(|s: &str| s.starts_with(ident_start))
        .parse_next(input)
}

fn ident_string(input: &mut &str) -> ModalResult<String> {
    lex(ident).map(String::from).parse_next(input)
}

/// Match a keyword, ensuring it's not a prefix of a longer identifier.
fn keyword<'i>(kw: &'static str) -> impl FnMut(&mut &'i str) -> ModalResult<()> {
    move |input: &mut &'i str| {
        let checkpoint = input.checkpoint();
        let word = lex(ident).parse_next(input)?;
        if word == kw {
            Ok(())
        } else {
            input.reset(&checkpoint);
            Err(ErrMode::Backtrack(ContextError::new()))
        }
    }
}

// ── Types ──

fn typ(input: &mut &str) -> ModalResult<Type> {
    let first = typ_atom.context(StrContext::Label("type")).parse_next(input)?;
    let rest: Vec<Type> = repeat(0.., preceded(lex('|'), typ_atom)).parse_next(input)?;
    if rest.is_empty() {
        Ok(first)
    } else {
        let mut variants = vec![first];
        variants.extend(rest);
        Ok(Type::Union(variants))
    }
}

fn typ_atom(input: &mut &str) -> ModalResult<Type> {
    alt((typ_list, typ_map, typ_scalar)).parse_next(input)
}

/// `[type]`
fn typ_list(input: &mut &str) -> ModalResult<Type> {
    let inner = delimited(lex('['), cut_err(typ), cut_err(lex(']'))).parse_next(input)?;
    Ok(Type::List(Box::new(inner)))
}

/// `{string = type}`
fn typ_map(input: &mut &str) -> ModalResult<Type> {
    lex('{').parse_next(input)?;
    cut_err(keyword("string")).parse_next(input)?;
    cut_err(lex('=')).parse_next(input)?;
    let inner = cut_err(typ).parse_next(input)?;
    cut_err(lex('}')).parse_next(input)?;
    Ok(Type::Map(Box::new(inner)))
}

fn typ_scalar(input: &mut &str) -> ModalResult<Type> {
    lex(ident)
        .verify_map(|s| match s {
            "string" => Some(Type::String),
            "number" | "int" => Some(Type::Number),
            "bool" => Some(Type::Bool),
            "duration" => Some(Type::Duration),
            "path" => Some(Type::Path),
            _ => None,
        })
        .parse_next(input)
}

// ── Expressions ──

fn expr(input: &mut &str) -> ModalResult<Expr> {
    if_expr.parse_next(input)
}

fn if_expr(input: &mut &str) -> ModalResult<Expr> {
    let checkpoint = input.checkpoint();
    if keyword("if").parse_next(input).is_ok() {
        let cond = cut_err(expr)
            .context(StrContext::Label("if condition"))
            .parse_next(input)?;
        cut_err(keyword("then"))
            .context(StrContext::Label("'then'"))
            .parse_next(input)?;
        let then_val = cut_err(expr)
            .context(StrContext::Label("then value"))
            .parse_next(input)?;
        cut_err(keyword("else"))
            .context(StrContext::Label("'else'"))
            .parse_next(input)?;
        let else_val = cut_err(expr)
            .context(StrContext::Label("else value"))
            .parse_next(input)?;
        Ok(Expr::If(Box::new(cond), Box::new(then_val), Box::new(else_val)))
    } else {
        input.reset(&checkpoint);
        or_expr.parse_next(input)
    }
}

fn or_expr(input: &mut &str) -> ModalResult<Expr> {
    logical_chain(input, "or", BinOp::Or, and_expr)
}

fn and_expr(input: &mut &str) -> ModalResult<Expr> {
    logical_chain(input, "and", BinOp::And, not_expr)
}

/// A left-associative chain of `operand (kw operand)*`.
fn logical_chain(
    input: &mut &str,
    kw: &'static str,
    op: BinOp,
    mut operand: impl FnMut(&mut &str) -> ModalResult<Expr>,
) -> ModalResult<Expr> {
    let mut lhs = operand(input)?;
    while keyword(kw).parse_next(input).is_ok() {
        let rhs = cut_err(&mut operand)
            .context(StrContext::Label("operand"))
            .parse_next(input)?;
        lhs = Expr::BinOp(Box::new(lhs), op.clone(), Box::new(rhs));
    }
    Ok(lhs)
}

fn not_expr(input: &mut &str) -> ModalResult<Expr> {
    if keyword("not").parse_next(input).is_ok() {
        let operand = cut_err(not_expr)
            .context(StrContext::Label("operand"))
            .parse_next(input)?;
        return Ok(Expr::Not(Box::new(operand)));
    }
    add_expr.parse_next(input)
}

fn add_expr(input: &mut &str) -> ModalResult<Expr> {
    let first = cmp_expr.parse_next(input)?;
    repeat(0.., preceded(lex('+'), cmp_expr))
        .fold(
            move || first.clone(),
            |acc, rhs| Expr::Add(Box::new(acc), Box::new(rhs)),
        )
        .parse_next(input)
}

fn pipe_expr(input: &mut &str) -> ModalResult<Expr> {
    let first = primary.parse_next(input)?;
    let pipes: Vec<(Vec<String>, Vec<Expr>)> = repeat(0.., preceded(lex('|'), pipe_segment)).parse_next(input)?;
    Ok(pipes
        .into_iter()
        .fold(first, |acc, (name, args)| Expr::Pipe(Box::new(acc), name, args)))
}

fn pipe_segment(input: &mut &str) -> ModalResult<(Vec<String>, Vec<Expr>)> {
    let path = name_path.parse_next(input)?;
    let args = opt(delimited(lex('('), arg_list, lex(')')))
        .map(|a| a.unwrap_or_default())
        .parse_next(input)?;
    Ok((path, args))
}

fn cmp_expr(input: &mut &str) -> ModalResult<Expr> {
    let lhs = pipe_expr.parse_next(input)?;
    let op = opt(alt((lex("==").value(BinOp::Eq), lex("!=").value(BinOp::Ne)))).parse_next(input)?;
    match op {
        Some(op) => {
            let rhs = cut_err(pipe_expr)
                .context(StrContext::Label("comparison rhs"))
                .parse_next(input)?;
            Ok(Expr::BinOp(Box::new(lhs), op, Box::new(rhs)))
        }
        None => Ok(lhs),
    }
}

fn primary(input: &mut &str) -> ModalResult<Expr> {
    alt((
        string_expr,
        raw_string_expr,
        heredoc_expr,
        number_expr,
        bool_expr,
        null_expr,
        list_expr,
        map_expr,
        alt((group_expr, target_pattern.map(Expr::TargetPattern), call_or_ref)),
    ))
    .context(StrContext::Label("expression"))
    .parse_next(input)
}

/// `( expr )`. Grouping is transparent in the AST: the formatter keeps
/// expression source text verbatim, so it never needs to re-insert parens.
/// A `(` after a name is a call, consumed by `call_or_ref` and `pipe_segment`
/// before an operand starts, so it never reaches this rule.
fn group_expr(input: &mut &str) -> ModalResult<Expr> {
    lex('(').parse_next(input)?;
    let inner = cut_err(expr)
        .context(StrContext::Label("grouped expression"))
        .parse_next(input)?;
    cut_err(lex(')'))
        .context(StrContext::Label("closing ')'"))
        .parse_next(input)?;
    Ok(inner)
}

fn number_expr(input: &mut &str) -> ModalResult<Expr> {
    use bigdecimal::BigDecimal;
    use std::str::FromStr;

    // Digits + optional decimal part (no trailing-whitespace consumption
    // yet — a duration unit must sit flush against the digits).
    let digits: &str = take_while(1.., |c: char| c.is_ascii_digit()).parse_next(input)?;
    let frac = opt(('.', take_while(1.., |c: char| c.is_ascii_digit()))).parse_next(input)?;
    let num_str = match frac {
        Some((_, f)) => format!("{digits}.{f}"),
        None => digits.to_owned(),
    };

    // If a duration unit follows immediately (no whitespace), emit a
    // Duration literal. `ns`/`us`/`ms` are tried before `s`/`m` so the
    // longer suffix wins. After the unit we require that the next char
    // isn't alphanumeric/underscore — otherwise `5seconds` would be
    // mis-parsed as `5s` + `econds`.
    let checkpoint = input.checkpoint();
    if let Some(unit) = opt(alt(("ns", "us", "ms", "s", "m", "h", "d"))).parse_next(input)? {
        let next_is_word = input
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        if !next_is_word {
            let duration =
                crate::value::parse_duration(&num_str, unit).map_err(|_| ErrMode::Backtrack(ContextError::new()))?;
            ws(input)?;
            return Ok(Expr::Duration(duration));
        }
        input.reset(&checkpoint);
    }

    ws(input)?;
    let n = BigDecimal::from_str(&num_str).map_err(|_| ErrMode::Backtrack(ContextError::new()))?;
    Ok(Expr::Number(n))
}

fn bool_expr(input: &mut &str) -> ModalResult<Expr> {
    let checkpoint = input.checkpoint();
    let word = lex(ident).parse_next(input)?;
    match word {
        "true" => Ok(Expr::Bool(true)),
        "false" => Ok(Expr::Bool(false)),
        _ => {
            input.reset(&checkpoint);
            Err(ErrMode::Backtrack(ContextError::new()))
        }
    }
}

fn null_expr(input: &mut &str) -> ModalResult<Expr> {
    let checkpoint = input.checkpoint();
    let word = lex(ident).parse_next(input)?;
    match word {
        "null" => Ok(Expr::Null),
        _ => {
            input.reset(&checkpoint);
            Err(ErrMode::Backtrack(ContextError::new()))
        }
    }
}

fn list_expr(input: &mut &str) -> ModalResult<Expr> {
    delimited(
        lex('['),
        opt((separated(1.., expr, lex(',')), opt(lex(','))))
            .map(|items| items.map(|(values, _)| values).unwrap_or_default()),
        lex(']'),
    )
    .map(Expr::List)
    .parse_next(input)
}

fn map_expr(input: &mut &str) -> ModalResult<Expr> {
    delimited(
        lex('{'),
        opt((separated(1.., map_entry, lex(',')), opt(lex(','))))
            .map(|items| items.map(|(values, _)| values).unwrap_or_default()),
        lex('}'),
    )
    .map(Expr::Map)
    .parse_next(input)
}

/// `"key" = value` or `key: type = value`
fn map_entry(input: &mut &str) -> ModalResult<MapEntry> {
    let name = alt((lex(plain_string), lex(plain_raw_string), ident_string)).parse_next(input)?;
    let typ = opt(preceded(lex(':'), cut_err(typ))).parse_next(input)?;
    cut_err(lex('='))
        .context(StrContext::Label("'=' in map entry"))
        .parse_next(input)?;
    let value = cut_err(expr)
        .context(StrContext::Label("map entry value"))
        .parse_next(input)?;
    Ok(MapEntry { name, typ, value })
}

fn matrix_ref_key(input: &mut &str) -> ModalResult<Expr> {
    expr.parse_next(input)
}

/// A dotted name such as `trim`, `go.packages` or `server.path`, one segment
/// per name. Calls, pipes and references all read names with this rule.
fn name_path(input: &mut &str) -> ModalResult<Vec<String>> {
    separated(1.., ident_string, lex('.')).parse_next(input)
}

fn call_or_ref(input: &mut &str) -> ModalResult<Expr> {
    let checkpoint = input.checkpoint();
    let path = name_path.parse_next(input)?;
    // Reject keywords so they don't get parsed as references
    if let [name] = path.as_slice()
        && matches!(name.as_str(), "if" | "then" | "else" | "and" | "or" | "not")
    {
        input.reset(&checkpoint);
        return Err(ErrMode::Backtrack(ContextError::new()));
    }

    if opt(lex('(')).parse_next(input)?.is_some() {
        // A named-argument call to a bare name is a parameterized target
        // reference. Positional calls are function calls.
        if let [name] = path.as_slice() {
            let args_checkpoint = input.checkpoint();
            match named_argument_list.parse_next(input) {
                Ok(args) => {
                    cut_err(lex(')'))
                        .context(StrContext::Label("closing ')'"))
                        .parse_next(input)?;
                    let fields: Vec<String> = repeat(0.., preceded(lex('.'), ident_string)).parse_next(input)?;
                    return Ok(Expr::TargetCall {
                        name: name.clone(),
                        keys: None,
                        args,
                        fields,
                    });
                }
                Err(ErrMode::Backtrack(_)) => input.reset(&args_checkpoint),
                Err(error) => return Err(error),
            }
        }
        let args = arg_list.parse_next(input)?;
        cut_err(lex(')'))
            .context(StrContext::Label("closing ')'"))
            .parse_next(input)?;
        return Ok(Expr::Call(path, args));
    }

    let name = match <[String; 1]>::try_from(path) {
        Ok([name]) => name,
        // A dotted name that isn't called is a reference such as `target.field`.
        Err(path) => return Ok(Expr::Ref(path)),
    };

    // Matrix slice reference: name[expr1, expr2]
    if opt('[').parse_next(input)?.is_some() {
        let keys: Vec<Expr> = separated(1.., matrix_ref_key, lex(',')).parse_next(input)?;
        cut_err(lex(']'))
            .context(StrContext::Label("closing ']' in matrix ref"))
            .parse_next(input)?;
        if opt(lex('(')).parse_next(input)?.is_some() {
            let args = opt(named_argument_list).parse_next(input)?.unwrap_or_default();
            cut_err(lex(')'))
                .context(StrContext::Label("closing ')' in matrix call"))
                .parse_next(input)?;
            let fields: Vec<String> = repeat(0.., preceded(lex('.'), ident_string)).parse_next(input)?;
            return Ok(Expr::TargetCall {
                name,
                keys: Some(keys),
                args,
                fields,
            });
        }
        let fields: Vec<String> = repeat(0.., preceded(lex('.'), ident_string)).parse_next(input)?;
        return Ok(Expr::MatrixRef { name, keys, fields });
    }

    Ok(Expr::Ref(vec![name]))
}

fn arg_list(input: &mut &str) -> ModalResult<Vec<Expr>> {
    separated(0.., expr, lex(',')).parse_next(input)
}

fn named_argument(input: &mut &str) -> ModalResult<Field> {
    let checkpoint = input.checkpoint();
    let name = ident_string.parse_next(input)?;
    if opt(lex('=')).parse_next(input)?.is_none() {
        input.reset(&checkpoint);
        return Err(ErrMode::Backtrack(ContextError::new()));
    }
    let value = cut_err(expr)
        .context(StrContext::Label("named argument value"))
        .parse_next(input)?;
    Ok(Field { name, value })
}

fn named_argument_list(input: &mut &str) -> ModalResult<Vec<Field>> {
    (separated(1.., named_argument, lex(',')), opt(lex(',')))
        .map(|(args, _)| args)
        .parse_next(input)
}

// ── String Parsing ──

/// Parse a plain double-quoted string with no interpolation, returning just the content.
fn plain_string(input: &mut &str) -> ModalResult<String> {
    '"'.parse_next(input)?;
    let content: String = take_while(0.., |c: char| c != '"' && c != '\n')
        .parse_next(input)?
        .to_owned();
    cut_err('"')
        .context(StrContext::Label("closing '\"'"))
        .parse_next(input)?;
    Ok(content)
}

/// Single-quoted raw string: no escapes, no interpolation.
/// Content is taken verbatim until the closing `'`.
fn raw_string_expr(input: &mut &str) -> ModalResult<Expr> {
    '\''.parse_next(input)?;
    let content: &str = take_while(0.., |c: char| c != '\'').parse_next(input)?;
    cut_err('\'')
        .context(StrContext::Label("closing '\\''"))
        .parse_next(input)?;
    ws(input)?;
    Ok(Expr::Str(vec![StringPart::Literal(content.to_owned())]))
}

/// Parse a plain single-quoted string, returning just the content.
fn plain_raw_string(input: &mut &str) -> ModalResult<String> {
    '\''.parse_next(input)?;
    let content: String = take_while(0.., |c: char| c != '\'').parse_next(input)?.to_owned();
    cut_err('\'')
        .context(StrContext::Label("closing '\\''"))
        .parse_next(input)?;
    Ok(content)
}

fn string_expr(input: &mut &str) -> ModalResult<Expr> {
    '"'.parse_next(input)?;
    let parts: Vec<StringPart> = repeat(0.., string_part).parse_next(input)?;
    cut_err('"')
        .context(StrContext::Label("closing '\"'"))
        .parse_next(input)?;
    ws(input)?;
    Ok(Expr::Str(parts))
}

fn string_part(input: &mut &str) -> ModalResult<StringPart> {
    alt((string_interpolation, string_literal)).parse_next(input)
}

fn string_interpolation(input: &mut &str) -> ModalResult<StringPart> {
    "#{".parse_next(input)?;
    let e = cut_err(expr)
        .context(StrContext::Label("interpolation expression"))
        .parse_next(input)?;
    cut_err('}')
        .context(StrContext::Label("closing '}'"))
        .parse_next(input)?;
    Ok(StringPart::Interpolation(e))
}

fn string_literal(input: &mut &str) -> ModalResult<StringPart> {
    let mut result = String::new();
    loop {
        let chunk: &str = take_while(0.., |c: char| c != '"' && c != '\\' && c != '#').parse_next(input)?;
        result.push_str(chunk);

        if input.is_empty() || input.starts_with('"') || input.starts_with("#{") {
            break;
        }
        if input.starts_with('\\') {
            let _: char = any.parse_next(input)?;
            let escaped: char = cut_err(any)
                .context(StrContext::Label("escape character"))
                .parse_next(input)?;
            match escaped {
                'n' => result.push('\n'),
                'r' => result.push('\r'),
                't' => result.push('\t'),
                '"' => result.push('"'),
                '\\' => result.push('\\'),
                '#' => result.push('#'),
                other => {
                    result.push('\\');
                    result.push(other);
                }
            }
            continue;
        }
        if input.starts_with('#') {
            let _: char = any.parse_next(input)?;
            result.push('#');
            continue;
        }
        break;
    }
    if result.is_empty() {
        return Err(ErrMode::Backtrack(ContextError::new()));
    }
    Ok(StringPart::Literal(result))
}

// ── Heredoc Parsing ──

fn heredoc_expr(input: &mut &str) -> ModalResult<Expr> {
    "<<".parse_next(input)?;
    let strip = opt('-').parse_next(input)?.is_some();
    let label: &str = cut_err(take_while(1.., |c: char| c.is_ascii_alphanumeric() || c == '_'))
        .context(StrContext::Label("heredoc label"))
        .parse_next(input)?;
    let label = label.to_owned();
    cut_err('\n')
        .context(StrContext::Label("newline after heredoc label"))
        .parse_next(input)?;

    let mut parts: Vec<StringPart> = Vec::new();
    loop {
        // Check if this line is the terminator
        let line_start = *input;
        let leading: &str = take_while(0.., |c: char| c == ' ' || c == '\t').parse_next(input)?;
        if input.starts_with(label.as_str()) {
            let rest_after_label = &input[label.len()..];
            // Label must be followed by newline, EOF, or only whitespace
            if rest_after_label.is_empty() || rest_after_label.starts_with('\n') || rest_after_label.starts_with('\r') {
                *input = &input[label.len()..];
                // Consume trailing newline if present
                opt('\n').parse_next(input)?;
                ws(input)?;
                break;
            }
        }
        // Not the terminator — restore and parse this line as content
        *input = line_start;
        heredoc_line(&mut parts, input)?;
        if !leading.is_empty() && !strip {
            // Leading whitespace was consumed by our check; it's already
            // re-parsed by heredoc_line since we reset input above
        }
    }

    // Strip common leading indentation if <<- was used
    if strip {
        strip_indent(&mut parts);
        parts.retain(|p| !matches!(p, StringPart::Literal(s) if s.is_empty()));
    }

    // Remove trailing newline if present
    if let Some(StringPart::Literal(s)) = parts.last() {
        if s == "\n" {
            parts.pop();
        } else if s.ends_with('\n') {
            let trimmed = s[..s.len() - 1].to_owned();
            *parts.last_mut().expect("non-empty") = StringPart::Literal(trimmed);
        }
    }

    Ok(Expr::Str(parts))
}

/// Parse one line of heredoc content (up to and including the newline),
/// handling `#{}` interpolation.
fn heredoc_line(parts: &mut Vec<StringPart>, input: &mut &str) -> ModalResult<()> {
    loop {
        let chunk: &str = take_while(0.., |c: char| c != '\n' && c != '#').parse_next(input)?;
        if !chunk.is_empty() {
            push_literal(parts, chunk);
        }

        if input.is_empty() {
            break;
        }
        if input.starts_with('\n') {
            let _: char = any.parse_next(input)?;
            push_literal(parts, "\n");
            break;
        }
        if input.starts_with("#{") {
            "#{".parse_next(input)?;
            let e = cut_err(expr)
                .context(StrContext::Label("heredoc interpolation"))
                .parse_next(input)?;
            cut_err('}')
                .context(StrContext::Label("closing '}'"))
                .parse_next(input)?;
            parts.push(StringPart::Interpolation(e));
            continue;
        }
        if input.starts_with('#') {
            let _: char = any.parse_next(input)?;
            push_literal(parts, "#");
            continue;
        }
        break;
    }
    Ok(())
}

/// Append to the last literal part if possible, otherwise push a new one.
fn push_literal(parts: &mut Vec<StringPart>, s: &str) {
    if let Some(StringPart::Literal(last)) = parts.last_mut() {
        last.push_str(s);
    } else {
        parts.push(StringPart::Literal(s.to_owned()));
    }
}

/// Strip the common leading whitespace from all lines in the heredoc.
///
/// A "line start" is either the very first part or the content immediately
/// after a `\n` in a literal. We only measure/strip indentation at those
/// positions — not in the middle of a line that happens to be split across
/// literal and interpolation parts.
fn strip_indent(parts: &mut [StringPart]) {
    // Pass 1: find minimum indentation at line starts
    let mut min_indent = usize::MAX;
    let mut at_line_start = true;
    for part in parts.iter() {
        if let StringPart::Literal(s) = part {
            for (i, segment) in s.split('\n').enumerate() {
                if i > 0 {
                    at_line_start = true;
                }
                if at_line_start && !segment.is_empty() {
                    let indent = segment.len() - segment.trim_start().len();
                    min_indent = min_indent.min(indent);
                    at_line_start = false;
                }
            }
        } else {
            at_line_start = false;
        }
    }
    if min_indent == 0 || min_indent == usize::MAX {
        return;
    }

    // Pass 2: strip min_indent chars from the start of each line
    at_line_start = true;
    for part in parts.iter_mut() {
        if let StringPart::Literal(s) = part {
            let mut result = String::new();
            for (i, segment) in s.split('\n').enumerate() {
                if i > 0 {
                    result.push('\n');
                    at_line_start = true;
                }
                if at_line_start && segment.len() >= min_indent {
                    result.push_str(&segment[min_indent..]);
                } else {
                    result.push_str(segment);
                }
                if !segment.is_empty() {
                    at_line_start = false;
                }
            }
            *s = result;
        } else {
            at_line_start = false;
        }
    }
}

// ── Fields ──

fn field<'i>(input: &mut &'i str) -> ModalResult<(Field, &'i str)> {
    let name = ident_string.parse_next(input)?;
    cut_err(lex('='))
        .context(StrContext::Label("'=' in field"))
        .parse_next(input)?;
    let before_value = *input;
    let value = cut_err(expr)
        .context(StrContext::Label("field value"))
        .parse_next(input)?;
    let value_source = &before_value[..before_value.len() - input.len()];
    Ok((Field { name, value }, value_source))
}

// ── Statements ──

fn module<'i>(input: &mut &'i str) -> ModalResult<ParsedModule<'i>> {
    let full_len = input.len();
    let mut known_types = HashMap::new();

    // Capture the leading comment block at the top of the file.
    let (module_doc, mut comments) = leading_module_doc(input);

    let mut statements = Vec::new();
    let mut sources = Vec::new();
    loop {
        let preceding = full_len - input.len();
        let (doc, mut leading_comments) = ws_capturing_doc(input);
        for comment in &mut leading_comments {
            comment.offset += preceding;
        }
        comments.extend(leading_comments);
        if input.is_empty() {
            break;
        }
        // Byte offset of the statement start (stored temporarily in pos.line,
        // converted to real line:col by parse() after parsing completes).
        let offset = full_len - input.len();
        let (mut stmt, mut inner_comments, fields, expression, param_type_explicit, matrix_keys) = alt((
            import_stmt.map(|(value, source)| {
                (
                    Statement::Import(value),
                    Vec::new(),
                    Vec::new(),
                    source,
                    false,
                    Vec::new(),
                )
            }),
            let_stmt.map(|(value, source)| (Statement::Let(value), Vec::new(), Vec::new(), source, false, Vec::new())),
            |input: &mut &'i str| {
                param_stmt(doc.clone(), &known_types, input).map(|(value, explicit, source)| {
                    (
                        Statement::Param(value),
                        Vec::new(),
                        Vec::new(),
                        source.unwrap_or(""),
                        explicit,
                        Vec::new(),
                    )
                })
            },
            |input: &mut &'i str| {
                group_stmt(doc.clone(), &known_types, input)
                    .map(|value| (Statement::Group(value), Vec::new(), Vec::new(), "", false, Vec::new()))
            },
            |input: &mut &'i str| {
                output_stmt(doc.clone(), input).map(|(value, source)| {
                    (
                        Statement::Output(value),
                        Vec::new(),
                        Vec::new(),
                        source,
                        false,
                        Vec::new(),
                    )
                })
            },
            |input: &mut &'i str| {
                target_stmt(doc.clone(), &known_types, input).map(|parsed| {
                    (
                        Statement::Target(parsed.target),
                        parsed.comments,
                        parsed.fields,
                        "",
                        false,
                        parsed.matrix_keys,
                    )
                })
            },
        ))
        .context(StrContext::Label("statement"))
        .parse_next(input)?;
        // Stash byte offset in pos.line — parse() will fix up to real line:col
        match &mut stmt {
            Statement::Import(i) => i.pos.line = offset,
            Statement::Target(b) => b.pos.line = offset,
            Statement::Let(l) => l.pos.line = offset,
            Statement::Param(p) => p.pos.line = offset,
            Statement::Group(t) => t.pos.line = offset,
            Statement::Output(o) => o.pos.line = offset,
        }
        match &stmt {
            Statement::Let(binding) => {
                if let Some(typ) = binding.typ.clone().or_else(|| infer_type(&binding.value, &known_types)) {
                    known_types.insert(binding.name.clone(), typ);
                }
            }
            Statement::Param(param) => {
                known_types.insert(param.name.clone(), param.typ.clone());
            }
            _ => {}
        }
        for comment in &mut inner_comments {
            comment.offset += offset;
        }
        comments.extend(inner_comments);
        sources.push(StatementSource {
            start: offset,
            end: full_len - input.len(),
            expression,
            param_type_explicit,
            fields: fields
                .into_iter()
                .map(|mut field| {
                    field.start += offset;
                    field
                })
                .collect(),
            matrix_keys,
        });
        statements.push(stmt);
    }
    Ok(ParsedModule {
        module: Module {
            doc: module_doc,
            statements,
        },
        comments,
        statements: sources,
    })
}

/// Extract the leading comment block if it's followed by a blank line
/// (making it "unattached" to any statement). Consumes the comment and
/// trailing blank line(s). If the comment runs directly into a statement
/// without a blank line separator, nothing is consumed and None is returned
/// (ws_capturing_doc will pick it up for the first statement instead).
fn leading_module_doc<'i>(input: &mut &'i str) -> (Option<String>, Vec<Comment<'i>>) {
    let start_len = input.len();
    // Skip leading whitespace (but not comments)
    let _ = take_while::<_, _, ErrMode<ContextError>>(0.., |c: char| c == ' ' || c == '\t' || c == '\r' || c == '\n')
        .parse_next(input);

    if !input.starts_with('#') {
        return (None, Vec::new());
    }

    // Save position — we'll only commit if we find a blank line after
    let saved = *input;

    // Collect comment lines
    let mut doc_lines: Vec<String> = Vec::new();
    let mut comments = Vec::new();
    loop {
        if !input.starts_with('#') {
            break;
        }
        let offset = start_len - input.len();
        let text = comment_line(input);
        comments.push(Comment { offset, text });
        let line = text
            .strip_prefix("# ")
            .unwrap_or_else(|| text.strip_prefix('#').unwrap_or(text));
        doc_lines.push(line.trim_end_matches('\r').to_owned());
    }

    // Check if there's a blank line (or EOF) separating this target from what follows
    let _ =
        take_while::<_, _, ErrMode<ContextError>>(0.., |c: char| c == ' ' || c == '\t' || c == '\r').parse_next(input);
    let has_blank = input.is_empty() || input.starts_with('\n');

    if has_blank {
        // Unattached comment — consume and return as module doc
        if !doc_lines.is_empty() {
            return (Some(doc_lines.join("\n")), comments);
        }
        (None, comments)
    } else {
        // Comment is directly attached to a statement — rewind
        *input = saved;
        (None, Vec::new())
    }
}

fn import_stmt<'i>(input: &mut &'i str) -> ModalResult<(Import, &'i str)> {
    keyword("import").parse_next(input)?;
    let before_url = *input;
    let url = cut_err(alt((plain_raw_string, plain_string)))
        .context(StrContext::Label("import URL string"))
        .parse_next(input)?;
    let url_source = &before_url[..before_url.len() - input.len()];
    // `plain_string` / `plain_raw_string` don't eat trailing whitespace, so
    // do it here before probing for the optional `as <ident>` clause.
    ws(input)?;
    let alias = opt(preceded(
        keyword("as"),
        cut_err(ident_string).context(StrContext::Label("import alias")),
    ))
    .parse_next(input)?;
    Ok((
        Import {
            pos: Pos::default(),
            url,
            alias,
        },
        url_source,
    ))
}

fn let_stmt<'i>(input: &mut &'i str) -> ModalResult<(Let, &'i str)> {
    keyword("let").parse_next(input)?;
    let name = cut_err(ident_string)
        .context(StrContext::Label("let binding name"))
        .parse_next(input)?;
    let typ = opt(preceded(lex(':'), typ)).parse_next(input)?;
    cut_err(lex('='))
        .context(StrContext::Label("'=' in let"))
        .parse_next(input)?;
    let before_value = *input;
    let value = cut_err(expr)
        .context(StrContext::Label("let value"))
        .parse_next(input)?;
    let value_source = &before_value[..before_value.len() - input.len()];
    Ok((
        Let {
            pos: Pos::default(),
            name,
            typ,
            value,
        },
        value_source,
    ))
}

fn param_stmt<'i>(
    doc: Option<String>,
    known_types: &HashMap<String, Type>,
    input: &mut &'i str,
) -> ModalResult<(Param, bool, Option<&'i str>)> {
    keyword("param").parse_next(input)?;
    let name = cut_err(ident_string)
        .context(StrContext::Label("param name"))
        .parse_next(input)?;

    // Type annotation is optional if a default value is provided.
    let explicit_type = opt(preceded(lex(':'), typ)).parse_next(input)?;
    let has_explicit_type = explicit_type.is_some();
    let (default, default_source) = if opt(lex('=')).parse_next(input)?.is_some() {
        let before_value = *input;
        let value = cut_err(expr).parse_next(input)?;
        (Some(value), Some(&before_value[..before_value.len() - input.len()]))
    } else {
        (None, None)
    };

    let t = match (explicit_type, &default) {
        (Some(t), _) => t,
        (None, Some(d)) => match infer_type(d, known_types) {
            Some(t) => t,
            None => {
                return cut_err(winnow::combinator::fail::<_, (Param, bool, Option<&'i str>), _>)
                    .context(StrContext::Label("cannot infer type for param; add explicit : type"))
                    .parse_next(input);
            }
        },
        (None, None) => {
            return cut_err(winnow::combinator::fail::<_, (Param, bool, Option<&'i str>), _>)
                .context(StrContext::Label("param requires a type or default value"))
                .parse_next(input);
        }
    };

    Ok((
        Param {
            pos: Pos::default(),
            name,
            doc,
            typ: t,
            default,
        },
        has_explicit_type,
        default_source,
    ))
}

fn formal_param(input: &mut &str, known_types: &HashMap<String, Type>) -> ModalResult<Param> {
    let name = ident_string.parse_next(input)?;
    let explicit_type = opt(preceded(lex(':'), typ)).parse_next(input)?;
    let default = if opt(lex('=')).parse_next(input)?.is_some() {
        Some(
            cut_err(expr)
                .context(StrContext::Label("parameter default"))
                .parse_next(input)?,
        )
    } else {
        None
    };
    let typ = match (explicit_type, &default) {
        (Some(typ), _) => typ,
        (None, Some(value)) => match infer_type(value, known_types) {
            Some(typ) => typ,
            None => {
                return cut_err(winnow::combinator::fail::<_, Param, _>)
                    .context(StrContext::Label("cannot infer parameter type; add : type"))
                    .parse_next(input);
            }
        },
        (None, None) => {
            return cut_err(winnow::combinator::fail::<_, Param, _>)
                .context(StrContext::Label("parameter requires a type or default value"))
                .parse_next(input);
        }
    };
    Ok(Param {
        pos: Pos::default(),
        name,
        doc: None,
        typ,
        default,
    })
}

fn formal_params(input: &mut &str, known_types: &HashMap<String, Type>) -> ModalResult<Vec<Param>> {
    let mut known_types = known_types.clone();
    delimited(
        lex('('),
        opt((
            separated(
                1..,
                |input: &mut &str| {
                    let param = formal_param(input, &known_types)?;
                    known_types.insert(param.name.clone(), param.typ.clone());
                    Ok(param)
                },
                lex(','),
            ),
            opt(lex(',')),
        ))
        .map(|params| params.map(|(values, _)| values).unwrap_or_default()),
        lex(')'),
    )
    .parse_next(input)
}

/// Infer an expression's type from its shape and earlier bindings.
fn infer_type(expr: &Expr, known_types: &HashMap<String, Type>) -> Option<Type> {
    match expr {
        Expr::Str(_) => Some(Type::String),
        Expr::Number(_) => Some(Type::Number),
        Expr::Bool(_) => Some(Type::Bool),
        Expr::Duration(_) => Some(Type::Duration),
        Expr::List(items) => {
            let elem = infer_type(items.first()?, known_types)?;
            Some(Type::List(Box::new(elem)))
        }
        Expr::Map(fields) => {
            let fields = fields
                .iter()
                .map(|field| {
                    let typ = field
                        .typ
                        .clone()
                        .or_else(|| infer_type(&field.value, known_types))
                        .or_else(|| matches!(field.value, Expr::Null).then_some(Type::String))?;
                    let typ = if matches!(field.value, Expr::Null) {
                        Type::Optional(Box::new(typ))
                    } else {
                        typ
                    };
                    Some((
                        field.name.clone(),
                        crate::value::StructField {
                            typ,
                            default: None,
                            description: None,
                        },
                    ))
                })
                .collect::<Option<Vec<_>>>()?;
            Some(Type::Struct(crate::value::StructType {
                description: None,
                fields,
            }))
        }
        Expr::Call(path, _) | Expr::Pipe(_, path, _) => match path.as_slice() {
            [name] if !known_types.contains_key(name) => crate::expr::builtin_return_type(name),
            _ => None,
        },
        Expr::Ref(parts) if parts.len() == 1 => known_types.get(&parts[0]).cloned(),
        Expr::If(_, then_val, _) => infer_type(then_val, known_types),
        Expr::Add(lhs, _) => infer_type(lhs, known_types),
        _ => None,
    }
}

fn group_stmt(doc: Option<String>, known_types: &HashMap<String, Type>, input: &mut &str) -> ModalResult<Group> {
    keyword("group").parse_next(input)?;
    let name = cut_err(ident_string)
        .context(StrContext::Label("group name"))
        .parse_next(input)?;
    let params = opt(|input: &mut &str| formal_params(input, known_types))
        .parse_next(input)?
        .unwrap_or_default();
    cut_err(lex('='))
        .context(StrContext::Label("'=' in group"))
        .parse_next(input)?;
    let members = cut_err(delimited(lex('['), separated(0.., group_member, lex(',')), lex(']')))
        .context(StrContext::Label("group member list"))
        .parse_next(input)?;
    Ok(Group {
        pos: Pos::default(),
        name,
        doc,
        params,
        members,
    })
}

fn group_member(input: &mut &str) -> ModalResult<GroupMember> {
    if let Some(name) = opt(target_pattern).parse_next(input)? {
        return Ok(GroupMember {
            name,
            keys: None,
            args: Vec::new(),
        });
    }
    let name = dotted_ident.parse_next(input)?;
    let keys = opt(delimited(lex('['), separated(1.., matrix_ref_key, lex(',')), lex(']'))).parse_next(input)?;
    let args = opt(delimited(
        lex('('),
        opt(named_argument_list).map(Option::unwrap_or_default),
        lex(')'),
    ))
    .parse_next(input)?
    .unwrap_or_default();
    Ok(GroupMember { name, keys, args })
}

/// A dotted target name with at least one `*` wildcard, such as `lint-*`
/// or `app.*`. Each segment is an identifier in which `*` may stand for any
/// run of identifier characters.
fn target_pattern(input: &mut &str) -> ModalResult<String> {
    lex(
        take_while(1.., |c: char| ident_cont(c) || c == '.' || c == '*').verify(|s: &str| {
            s.contains('*')
                && s.split('.')
                    .all(|segment| segment.starts_with(|c: char| ident_start(c) || c == '*'))
        }),
    )
    .map(String::from)
    .parse_next(input)
}

fn dotted_ident(input: &mut &str) -> ModalResult<String> {
    let first = ident_string.parse_next(input)?;
    let rest: Vec<String> = repeat(0.., preceded(lex('.'), ident_string)).parse_next(input)?;
    if rest.is_empty() {
        Ok(first)
    } else {
        let mut result = first;
        for part in rest {
            result.push('.');
            result.push_str(&part);
        }
        Ok(result)
    }
}

fn output_stmt<'i>(doc: Option<String>, input: &mut &'i str) -> ModalResult<(Output, &'i str)> {
    keyword("output").parse_next(input)?;
    let name = cut_err(ident_string)
        .context(StrContext::Label("output name"))
        .parse_next(input)?;
    cut_err(lex('='))
        .context(StrContext::Label("'=' in output"))
        .parse_next(input)?;
    let before_value = *input;
    let value = cut_err(expr)
        .context(StrContext::Label("output value"))
        .parse_next(input)?;
    let value_source = &before_value[..before_value.len() - input.len()];
    Ok((
        Output {
            pos: Pos::default(),
            name,
            doc,
            value,
        },
        value_source,
    ))
}

/// A field inside a target body, with optional trailing comma.
fn target_field<'i>(input: &mut &'i str) -> ModalResult<(Field, &'i str, Vec<Comment<'i>>)> {
    let start_len = input.len();
    let (field, expression) = field(input)?;
    opt(lex(',')).parse_next(input)?;
    // Skip any comments after this field (before the next field or closing brace)
    let consumed = start_len - input.len();
    let mut comments = ws_and_comments(input)?;
    for comment in &mut comments {
        comment.offset += consumed;
    }
    Ok((field, expression, comments))
}

fn target_stmt<'i>(
    doc: Option<String>,
    known_types: &HashMap<String, Type>,
    input: &mut &'i str,
) -> ModalResult<ParsedTarget<'i>> {
    let start_len = input.len();
    let phase = if opt(keyword("pre")).parse_next(input)?.is_some() {
        Phase::Pre
    } else if opt(keyword("post")).parse_next(input)?.is_some() {
        Phase::Post
    } else {
        Phase::Default
    };
    // `protected`, `explicit`, and `large` are independent modifiers that may
    // appear in any order. Loop until none matches; reject duplicates so we
    // surface typos like `protected protected name = ...` as parse errors.
    let mut protected = false;
    let mut explicit = false;
    let mut large = false;
    loop {
        if opt(keyword("protected")).parse_next(input)?.is_some() {
            if protected {
                return Err(ErrMode::Cut(ContextError::new().add_context(
                    input,
                    &input.checkpoint(),
                    StrContext::Label("duplicate 'protected' modifier"),
                )));
            }
            protected = true;
        } else if opt(keyword("explicit")).parse_next(input)?.is_some() {
            if explicit {
                return Err(ErrMode::Cut(ContextError::new().add_context(
                    input,
                    &input.checkpoint(),
                    StrContext::Label("duplicate 'explicit' modifier"),
                )));
            }
            explicit = true;
        } else if opt(keyword("large")).parse_next(input)?.is_some() {
            if large {
                return Err(ErrMode::Cut(ContextError::new().add_context(
                    input,
                    &input.checkpoint(),
                    StrContext::Label("duplicate 'large' modifier"),
                )));
            }
            large = true;
        } else {
            break;
        }
    }
    let name = ident_string.parse_next(input)?;
    // Optional matrix keys: name[key1, key2 = expr]
    let (matrix_keys, matrix_key_sources) = if opt(lex('[')).parse_next(input)?.is_some() {
        let keys: Vec<(MatrixKey, Option<&str>)> = separated(1.., matrix_key, lex(',')).parse_next(input)?;
        cut_err(lex(']'))
            .context(StrContext::Label("closing ']' in matrix keys"))
            .parse_next(input)?;
        keys.into_iter().unzip()
    } else {
        (vec![], vec![])
    };
    let params = opt(|input: &mut &str| formal_params(input, known_types))
        .parse_next(input)?
        .unwrap_or_default();

    // Once we see `name =`, this must be a target statement — commit to it
    cut_err(lex('='))
        .context(StrContext::Expected(winnow::error::StrContextValue::Description("'='")))
        .parse_next(input)?;
    let provider = cut_err(ident_string)
        .context(StrContext::Label("provider name"))
        .parse_next(input)?;

    // provider.resource or bare provider (like "exec")
    let resource = if opt(lex('.')).parse_next(input)?.is_some() {
        cut_err(ident_string)
            .context(StrContext::Label("resource name"))
            .parse_next(input)?
    } else {
        String::new()
    };

    cut_err(lex('{')).context(StrContext::Label("'{'")).parse_next(input)?;
    let comment_start = start_len - input.len();
    let mut comments = ws_and_comments(input)?;
    for comment in &mut comments {
        comment.offset += comment_start;
    }
    let mut fields = Vec::new();
    let mut field_starts = Vec::new();
    loop {
        let before = *input;
        let field_start = start_len - input.len();
        match target_field(input) {
            Ok((field, expression, mut field_comments)) => {
                for comment in &mut field_comments {
                    comment.offset += field_start;
                }
                comments.extend(field_comments);
                field_starts.push(FieldSource {
                    start: field_start,
                    expression,
                });
                fields.push(field);
            }
            Err(ErrMode::Backtrack(_)) => {
                *input = before;
                break;
            }
            Err(error) => return Err(error),
        }
    }
    cut_err(lex('}')).context(StrContext::Label("'}'")).parse_next(input)?;

    let (provider, resource) = if resource.is_empty() {
        (provider.clone(), provider)
    } else {
        (provider, resource)
    };

    Ok(ParsedTarget {
        target: Target {
            pos: Pos::default(),
            name,
            params,
            doc,
            phase,
            protected,
            explicit,
            large,
            matrix_keys,
            provider,
            resource,
            fields,
        },
        comments,
        fields: field_starts,
        matrix_keys: matrix_key_sources,
    })
}

/// `key` or `key = expr`, returning the source of `expr` for the formatter.
fn matrix_key<'i>(input: &mut &'i str) -> ModalResult<(MatrixKey, Option<&'i str>)> {
    let name = ident_string.parse_next(input)?;
    if opt(lex('=')).parse_next(input)?.is_none() {
        return Ok((MatrixKey { name, values: None }, None));
    }
    let before_values = *input;
    let values = cut_err(expr)
        .context(StrContext::Label("matrix key values"))
        .parse_next(input)?;
    let source = &before_values[..before_values.len() - input.len()];
    Ok((
        MatrixKey {
            name,
            values: Some(values),
        },
        Some(source),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_import() {
        let result = parse(r#"import "github.com/user/repo""#, "<test>").unwrap();
        assert_eq!(result.statements.len(), 1);
        match &result.statements[0] {
            Statement::Import(i) => {
                assert_eq!(i.url, "github.com/user/repo");
                assert_eq!(i.alias, None);
            }
            other => panic!("expected Import, got {other:?}"),
        }
    }

    #[test]
    fn parse_import_with_alias() {
        let result = parse(r#"import "github.com/user/repo" as bm"#, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Import(i) => {
                assert_eq!(i.url, "github.com/user/repo");
                assert_eq!(i.alias.as_deref(), Some("bm"));
            }
            other => panic!("expected Import, got {other:?}"),
        }
    }

    #[test]
    fn parse_import_alias_requires_identifier() {
        // Missing identifier after `as` is a hard error.
        let err = parse(r#"import "github.com/user/repo" as"#, "<test>").unwrap_err();
        assert!(
            err.message.contains("import alias") || err.message.contains("alias"),
            "got: {err:?}"
        );
    }

    #[test]
    fn parse_import_with_ref() {
        let result = parse(r#"import "github.com/user/repo/path#v1.0""#, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Import(i) => {
                assert_eq!(i.url, "github.com/user/repo/path#v1.0");
            }
            other => panic!("expected Import, got {other:?}"),
        }
    }

    #[test]
    fn parse_import_raw_string() {
        let result = parse("import 'github.com/user/repo'", "<test>").unwrap();
        match &result.statements[0] {
            Statement::Import(i) => {
                assert_eq!(i.url, "github.com/user/repo");
            }
            other => panic!("expected Import, got {other:?}"),
        }
    }

    #[test]
    fn parse_import_before_targets() {
        let input = r#"
import "github.com/user/repo"

server = exec {
  command = "build"
  output = "out"
}
"#;
        let result = parse(input, "<test>").unwrap();
        assert_eq!(result.statements.len(), 2);
        assert!(matches!(&result.statements[0], Statement::Import(_)));
        assert!(matches!(&result.statements[1], Statement::Target(_)));
    }

    #[test]
    fn parse_string_literal() {
        let result = parse(r#"let x = "hello""#, "<test>").unwrap();
        assert_eq!(result.statements.len(), 1);
        match &result.statements[0] {
            Statement::Let(l) => {
                assert_eq!(l.name, "x");
                assert_eq!(l.value, Expr::Str(vec![StringPart::Literal("hello".into())]));
            }
            _ => panic!("expected Let"),
        }
    }

    #[test]
    fn parse_string_interpolation() {
        let result = parse(r#"let x = "hello #{name}""#, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Let(l) => match &l.value {
                Expr::Str(parts) => {
                    assert_eq!(parts.len(), 2);
                    assert_eq!(parts[0], StringPart::Literal("hello ".into()));
                    assert_eq!(parts[1], StringPart::Interpolation(Expr::Ref(vec!["name".into()])));
                }
                _ => panic!("expected Str"),
            },
            _ => panic!("expected Let"),
        }
    }

    #[test]
    fn parse_interpolation_with_pipe() {
        let result = parse(r##"let x = "#{exec("cmd") | trim}""##, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Let(l) => match &l.value {
                Expr::Str(parts) => {
                    assert_eq!(parts.len(), 1);
                    match &parts[0] {
                        StringPart::Interpolation(Expr::Pipe(inner, name, _)) => {
                            assert_eq!(name, &["trim"]);
                            assert!(matches!(inner.as_ref(), Expr::Call(..)));
                        }
                        _ => panic!("expected interpolated pipe"),
                    }
                }
                _ => panic!("expected Str"),
            },
            _ => panic!("expected Let"),
        }
    }

    #[test]
    fn parse_int() {
        let result = parse("let x = 42", "<test>").unwrap();
        match &result.statements[0] {
            Statement::Let(l) => assert_eq!(l.value, Expr::Number(42.into())),
            _ => panic!("expected Let"),
        }
    }

    #[test]
    fn parse_bool() {
        let result = parse("let x = true", "<test>").unwrap();
        match &result.statements[0] {
            Statement::Let(l) => assert_eq!(l.value, Expr::Bool(true)),
            _ => panic!("expected Let"),
        }
    }

    #[test]
    fn parse_duration_literals() {
        use crate::value::Duration;
        let cases: &[(&str, Duration)] = &[
            ("5s", Duration::from_secs(5)),
            ("500ms", Duration::from_millis(500)),
            ("2m", Duration::from_secs(120)),
            ("1h", Duration::from_secs(3600)),
            ("1.5h", Duration::from_secs(5400)),
            ("1d", Duration::from_secs(86400)),
        ];
        for (literal, expected) in cases {
            let src = format!("let t = {literal}");
            let result = parse(&src, "<test>").unwrap_or_else(|e| panic!("parse '{literal}': {e}"));
            match &result.statements[0] {
                Statement::Let(l) => assert_eq!(l.value, Expr::Duration(*expected), "literal {literal}"),
                _ => panic!("expected Let"),
            }
        }
    }

    #[test]
    fn parse_duration_vs_number_disambiguation() {
        // Plain digits with no suffix → Number.
        let result = parse("let x = 5", "<test>").unwrap();
        assert!(matches!(&result.statements[0], Statement::Let(l) if matches!(l.value, Expr::Number(_))));
        // Digits + duration unit → Duration.
        let result = parse("let x = 5s", "<test>").unwrap();
        assert!(matches!(&result.statements[0], Statement::Let(l) if matches!(l.value, Expr::Duration(_))));
    }

    #[test]
    fn parse_duration_type_annotation() {
        let result = parse("param timeout : duration = 30s", "<test>").unwrap();
        match &result.statements[0] {
            Statement::Param(p) => {
                assert_eq!(p.typ, Type::Duration);
                assert_eq!(p.default, Some(Expr::Duration(crate::value::Duration::from_secs(30))));
            }
            _ => panic!("expected Param"),
        }
    }

    #[test]
    fn parse_list() {
        let result = parse(r#"let x = ["a", "b"]"#, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Let(l) => match &l.value {
                Expr::List(items) => assert_eq!(items.len(), 2),
                _ => panic!("expected List"),
            },
            _ => panic!("expected Let"),
        }
    }

    #[test]
    fn parse_list_with_trailing_comma() {
        let result = parse("let x = [\n  \"a\",\n  \"b\",\n]", "<test>").unwrap();
        assert!(
            matches!(&result.statements[0], Statement::Let(l) if matches!(&l.value, Expr::List(items) if items.len() == 2))
        );
        assert!(parse("let x = []", "<test>").is_ok());
        assert!(parse("let x = [,]", "<test>").is_err());
        assert!(parse("let x = [1,,]", "<test>").is_err());
    }

    #[test]
    fn parse_map() {
        let result = parse(r#"let x = { a = 1, b = 2 }"#, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Let(l) => match &l.value {
                Expr::Map(fields) => {
                    assert_eq!(fields.len(), 2);
                    assert_eq!(fields[0].name, "a");
                    assert_eq!(fields[1].name, "b");
                }
                _ => panic!("expected Map"),
            },
            _ => panic!("expected Let"),
        }
    }

    #[test]
    fn parse_map_with_typed_keys_and_null() {
        let result = parse(r#"let person = {name: string = "Bob", age:int = null}"#, "<test>").unwrap();
        let Statement::Let(binding) = &result.statements[0] else {
            panic!("expected Let");
        };
        let Expr::Map(fields) = &binding.value else {
            panic!("expected Map");
        };
        assert_eq!(fields[0].typ, Some(Type::String));
        assert_eq!(fields[1].typ, Some(Type::Number));
        assert_eq!(fields[1].value, Expr::Null);
    }

    #[test]
    fn infer_heterogeneous_map_type() {
        let result = parse(r#"param person = {name: string = "Bob", age:int = null}"#, "<test>").unwrap();
        let Statement::Param(param) = &result.statements[0] else {
            panic!("expected Param");
        };
        let Type::Struct(st) = &param.typ else {
            panic!("expected per-field map type");
        };
        assert_eq!(st.field("name").unwrap().typ, Type::String);
        assert_eq!(st.field("age").unwrap().typ, Type::Optional(Box::new(Type::Number)));
    }

    #[test]
    fn parse_map_with_trailing_comma() {
        let result = parse("let x = {\n  a = 1,\n  b = 2,\n}", "<test>").unwrap();
        assert!(
            matches!(&result.statements[0], Statement::Let(l) if matches!(&l.value, Expr::Map(fields) if fields.len() == 2))
        );
        assert!(parse("let x = {}", "<test>").is_ok());
        assert!(parse("let x = {,}", "<test>").is_err());
        assert!(parse("let x = {a = 1,,}", "<test>").is_err());
    }

    #[test]
    fn parse_function_call() {
        let result = parse(r#"let x = exec("git rev-parse HEAD")"#, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Let(l) => match &l.value {
                Expr::Call(name, args) => {
                    assert_eq!(name, &["exec"]);
                    assert_eq!(args.len(), 1);
                }
                _ => panic!("expected Call"),
            },
            _ => panic!("expected Let"),
        }
    }

    #[test]
    fn parse_provider_function_call() {
        let result = parse(r#"let packages = go.packages("./...")"#, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Let(l) => match &l.value {
                Expr::Call(name, args) => {
                    assert_eq!(name, &["go", "packages"]);
                    assert_eq!(args.len(), 1);
                }
                _ => panic!("expected Call"),
            },
            _ => panic!("expected Let"),
        }
    }

    #[test]
    fn parse_pipe_chain() {
        let result = parse(r#"let x = exec("cmd") | trim | lines | uniq"#, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Let(l) => match &l.value {
                Expr::Pipe(inner, name, _) => {
                    assert_eq!(name, &["uniq"]);
                    match inner.as_ref() {
                        Expr::Pipe(_, name, _) => assert_eq!(name, &["lines"]),
                        _ => panic!("expected inner Pipe"),
                    }
                }
                _ => panic!("expected Pipe"),
            },
            _ => panic!("expected Let"),
        }
    }

    #[test]
    fn parse_pipe_into_provider_function() {
        let result = parse(r#"let x = "./..." | go.packages("example")"#, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Let(l) => match &l.value {
                Expr::Pipe(_, name, args) => {
                    assert_eq!(name, &["go", "packages"]);
                    assert_eq!(args.len(), 1);
                }
                _ => panic!("expected Pipe"),
            },
            _ => panic!("expected Let"),
        }
    }

    #[test]
    fn parse_call_keeps_each_name_in_its_path() {
        let result = parse(r#"let x = a.b.c(1)"#, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Let(l) => assert!(matches!(&l.value, Expr::Call(path, _) if path == &["a", "b", "c"])),
            _ => panic!("expected Let"),
        }
    }

    #[test]
    fn parse_pipe_with_args() {
        let result = parse(r#"let x = "a:b:c" | split(":")"#, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Let(l) => match &l.value {
                Expr::Pipe(_, name, args) => {
                    assert_eq!(name, &["split"]);
                    assert_eq!(args.len(), 1);
                }
                _ => panic!("expected Pipe"),
            },
            _ => panic!("expected Let"),
        }
    }

    #[test]
    fn parse_if_expr() {
        let result = parse(r#"let x = if env == "prod" then 3 else 1"#, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Let(l) => match &l.value {
                Expr::If(cond, then_val, else_val) => {
                    assert!(matches!(cond.as_ref(), Expr::BinOp(_, BinOp::Eq, _)));
                    assert_eq!(**then_val, Expr::Number(3.into()));
                    assert_eq!(**else_val, Expr::Number(1.into()));
                }
                _ => panic!("expected If"),
            },
            _ => panic!("expected Let"),
        }
    }

    #[test]
    fn parse_grouped_if_operands() {
        let value = parse_expr(
            r#"(if p == "" then ["--workspace"] else []) + ( if f == "" then [] else ["--", f] )"#,
            "<test>",
        )
        .unwrap();
        match value {
            Expr::Add(lhs, rhs) => {
                assert!(matches!(*lhs, Expr::If(..)));
                assert!(matches!(*rhs, Expr::If(..)));
            }
            other => panic!("expected Add, got {other:?}"),
        }
    }

    #[test]
    fn parse_grouping_is_transparent() {
        assert_eq!(
            parse_expr("((1))", "<test>").unwrap(),
            parse_expr("1", "<test>").unwrap()
        );
        assert!(matches!(
            parse_expr(r#"(x | trim) == "a""#, "<test>").unwrap(),
            Expr::BinOp(lhs, BinOp::Eq, _) if matches!(*lhs, Expr::Pipe(..))
        ));
        assert!(matches!(
            parse_expr(r#""a" == (x | trim)"#, "<test>").unwrap(),
            Expr::BinOp(_, BinOp::Eq, rhs) if matches!(*rhs, Expr::Pipe(..))
        ));
    }

    #[test]
    fn parse_grouping_leaves_calls_alone() {
        assert!(matches!(
            parse_expr("f (1)", "<test>").unwrap(),
            Expr::Call(path, args) if path == ["f"] && args.len() == 1
        ));
        assert!(matches!(
            parse_expr(r#"x | split((":"))"#, "<test>").unwrap(),
            Expr::Pipe(_, name, args) if name == ["split"] && args == [Expr::Str(vec![StringPart::Literal(":".into())])]
        ));
        assert!(matches!(
            parse_expr("t(a = (1))", "<test>").unwrap(),
            Expr::TargetCall { name, args, .. } if name == "t" && args[0].value == Expr::Number(1.into())
        ));
    }

    #[test]
    fn parse_logical_precedence() {
        let parsed = |source| parse_expr(source, "<test>").unwrap();
        let reference = |name: &str| Box::new(Expr::Ref(vec![name.into()]));
        let binary = |lhs, op, rhs| Box::new(Expr::BinOp(lhs, op, rhs));
        // or < and < not < +, and both chains are left-associative.
        assert_eq!(
            parsed("a or b and not c"),
            *binary(
                reference("a"),
                BinOp::Or,
                binary(reference("b"), BinOp::And, Box::new(Expr::Not(reference("c"))))
            )
        );
        assert_eq!(
            parsed("a and b or c"),
            *binary(
                binary(reference("a"), BinOp::And, reference("b")),
                BinOp::Or,
                reference("c")
            )
        );
        assert_eq!(
            parsed("a and b and c"),
            *binary(
                binary(reference("a"), BinOp::And, reference("b")),
                BinOp::And,
                reference("c")
            )
        );
        assert_eq!(
            parsed("not a == b"),
            Expr::Not(binary(reference("a"), BinOp::Eq, reference("b")))
        );
        assert_eq!(parsed("not not a"), Expr::Not(Box::new(Expr::Not(reference("a")))));
        assert!(matches!(
            parsed("if a and b then 1 else 2"),
            Expr::If(cond, ..) if matches!(*cond, Expr::BinOp(_, BinOp::And, _))
        ));
        assert!(matches!(
            parsed("not (a or b)"),
            Expr::Not(inner) if matches!(*inner, Expr::BinOp(_, BinOp::Or, _))
        ));
    }

    #[test]
    fn parse_pipe_binds_tighter_than_comparison() {
        let parsed = |source| parse_expr(source, "<test>").unwrap();
        let pipe = |value: &str, function: &str| {
            Box::new(Expr::Pipe(
                Box::new(Expr::Ref(vec![value.into()])),
                vec![function.into()],
                vec![],
            ))
        };
        let reference = |name: &str| Box::new(Expr::Ref(vec![name.into()]));
        assert_eq!(
            parsed("a == b | f"),
            Expr::BinOp(reference("a"), BinOp::Eq, pipe("b", "f"))
        );
        assert_eq!(
            parsed("a | f != b | g"),
            Expr::BinOp(pipe("a", "f"), BinOp::Ne, pipe("b", "g"))
        );
        assert_eq!(parsed("a + b | f"), Expr::Add(reference("a"), pipe("b", "f")));
        assert_eq!(
            parsed("a + b == c"),
            Expr::Add(
                reference("a"),
                Box::new(Expr::BinOp(reference("b"), BinOp::Eq, reference("c")))
            )
        );
    }

    #[test]
    fn parse_logical_keywords_are_reserved() {
        assert!(parse_expr("and", "<test>").is_err());
        assert!(parse_expr("a or", "<test>").is_err());
        assert_eq!(parse_expr("order", "<test>").unwrap(), Expr::Ref(vec!["order".into()]));
        assert_eq!(
            parse_expr("nothing", "<test>").unwrap(),
            Expr::Ref(vec!["nothing".into()])
        );
    }

    #[test]
    fn parse_unclosed_group_errors() {
        let error = parse_expr("(1 + 2", "<test>").unwrap_err();
        assert!(error.message.contains("closing ')'"), "{}", error.message);
    }

    #[test]
    fn parse_list_concat() {
        let result = parse(r#"let x = ["a"] + ["b"]"#, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Let(l) => {
                assert!(matches!(l.value, Expr::Add(..)));
            }
            _ => panic!("expected Let"),
        }
    }

    #[test]
    fn parse_dotted_ref() {
        let result = parse("let x = server.path", "<test>").unwrap();
        match &result.statements[0] {
            Statement::Let(l) => match &l.value {
                Expr::Ref(parts) => {
                    assert_eq!(parts, &["server", "path"]);
                }
                _ => panic!("expected Ref"),
            },
            _ => panic!("expected Let"),
        }
    }

    #[test]
    fn parse_param() {
        let result = parse("param environment : string", "<test>").unwrap();
        match &result.statements[0] {
            Statement::Param(p) => {
                assert_eq!(p.name, "environment");
                assert_eq!(p.typ, Type::String);
                assert_eq!(p.default, None);
            }
            _ => panic!("expected Param"),
        }
    }

    #[test]
    fn parse_param_with_default() {
        let result = parse("param replicas : number = 1", "<test>").unwrap();
        match &result.statements[0] {
            Statement::Param(p) => {
                assert_eq!(p.name, "replicas");
                assert_eq!(p.typ, Type::Number);
                assert_eq!(p.default, Some(Expr::Number(1.into())));
            }
            _ => panic!("expected Param"),
        }
    }

    #[test]
    fn parse_parameterized_target() {
        let result = parse(
            r#"image(tag : string, push = false) = exec { command = "build #{tag} #{push}" }"#,
            "<test>",
        )
        .unwrap();
        let Statement::Target(target) = &result.statements[0] else {
            panic!("expected target");
        };
        assert_eq!(target.name, "image");
        assert_eq!(target.params.len(), 2);
        assert_eq!(target.params[0].name, "tag");
        assert_eq!(target.params[0].typ, Type::String);
        assert_eq!(target.params[1].default, Some(Expr::Bool(false)));
    }

    #[test]
    fn parse_parameterized_group_calls_target_with_named_arguments() {
        let result = parse(
            r#"group publish(tag : string) = [image(tag = tag), notify(message = "done")]"#,
            "<test>",
        )
        .unwrap();
        let Statement::Group(group) = &result.statements[0] else {
            panic!("expected group");
        };
        assert_eq!(group.params.len(), 1);
        assert_eq!(group.members[0].name, "image");
        assert_eq!(group.members[0].args[0].name, "tag");
        assert_eq!(group.members[0].args[0].value, Expr::Ref(vec!["tag".into()]));
        assert_eq!(group.members[1].name, "notify");
    }

    #[test]
    fn parse_parameterized_target_reference_with_output() {
        let result = parse(
            r#"consumer = exec { command = compile(package = "api").path depends_on = [prepare(env = "prod")] }"#,
            "<test>",
        )
        .unwrap();
        let Statement::Target(target) = &result.statements[0] else {
            panic!("expected target");
        };
        assert_eq!(
            target.fields[0].value,
            Expr::TargetCall {
                name: "compile".into(),
                keys: None,
                args: vec![Field {
                    name: "package".into(),
                    value: Expr::Str(vec![StringPart::Literal("api".into())]),
                }],
                fields: vec!["path".into()],
            }
        );
        let Expr::List(items) = &target.fields[1].value else {
            panic!("expected list");
        };
        assert!(matches!(&items[0], Expr::TargetCall { name, fields, .. } if name == "prepare" && fields.is_empty()));
    }

    #[test]
    fn parse_param_inferred_type() {
        let result = parse("param verbose = false", "<test>").unwrap();
        match &result.statements[0] {
            Statement::Param(p) => {
                assert_eq!(p.name, "verbose");
                assert_eq!(p.typ, Type::Bool);
                assert_eq!(p.default, Some(Expr::Bool(false)));
            }
            _ => panic!("expected Param"),
        }
    }

    #[test]
    fn parse_param_inferred_list() {
        let result = parse(r#"param tags = ["a", "b"]"#, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Param(p) => {
                assert_eq!(p.typ, Type::List(Box::new(Type::String)));
            }
            _ => panic!("expected Param"),
        }
    }

    #[test]
    fn parse_param_inferred_int_list() {
        let result = parse("param ids = [1, 2]", "<test>").unwrap();
        match &result.statements[0] {
            Statement::Param(p) => {
                assert_eq!(p.typ, Type::List(Box::new(Type::Number)));
            }
            _ => panic!("expected Param"),
        }
    }

    #[test]
    fn parse_param_empty_list_fails() {
        assert!(parse("param items = []", "<test>").is_err());
    }

    #[test]
    fn parse_param_explicit_list_type() {
        let result = parse("param tags : [string]", "<test>").unwrap();
        match &result.statements[0] {
            Statement::Param(p) => {
                assert_eq!(p.typ, Type::List(Box::new(Type::String)));
                assert_eq!(p.default, None);
            }
            _ => panic!("expected Param"),
        }
    }

    #[test]
    fn parse_param_explicit_map_type() {
        let result = parse("param config : {string = number}", "<test>").unwrap();
        match &result.statements[0] {
            Statement::Param(p) => {
                assert_eq!(p.typ, Type::Map(Box::new(Type::Number)));
                assert_eq!(p.default, None);
            }
            _ => panic!("expected Param"),
        }
    }

    #[test]
    fn parse_param_nested_list_type() {
        let result = parse("param matrix : [[number]]", "<test>").unwrap();
        match &result.statements[0] {
            Statement::Param(p) => {
                assert_eq!(p.typ, Type::List(Box::new(Type::List(Box::new(Type::Number)))));
            }
            _ => panic!("expected Param"),
        }
    }

    #[test]
    fn parse_param_inferred_string() {
        let result = parse(r#"param name = "world""#, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Param(p) => {
                assert_eq!(p.name, "name");
                assert_eq!(p.typ, Type::String);
            }
            _ => panic!("expected Param"),
        }
    }

    #[test]
    fn parse_group() {
        let result = parse("group build = [server, image]", "<test>").unwrap();
        match &result.statements[0] {
            Statement::Group(t) => {
                assert_eq!(t.name, "build");
                assert_eq!(
                    t.members.iter().map(|call| call.name.as_str()).collect::<Vec<_>>(),
                    vec!["server", "image"]
                );
            }
            _ => panic!("expected Group"),
        }
    }

    #[test]
    fn parse_group_dotted() {
        let result = parse("group deploy = [staging.deploy]", "<test>").unwrap();
        match &result.statements[0] {
            Statement::Group(t) => {
                assert_eq!(
                    t.members.iter().map(|call| call.name.as_str()).collect::<Vec<_>>(),
                    vec!["staging.deploy"]
                );
            }
            _ => panic!("expected Group"),
        }
    }

    #[test]
    fn parse_group_target_patterns() {
        let result = parse("group lint = [lint-*, app.*, fmt]", "<test>").unwrap();
        let Statement::Group(group) = &result.statements[0] else {
            panic!("expected Group");
        };
        assert_eq!(
            group.members.iter().map(|call| call.name.as_str()).collect::<Vec<_>>(),
            vec!["lint-*", "app.*", "fmt"]
        );
    }

    #[test]
    fn parse_target_pattern_expression() {
        assert_eq!(
            parse_expr("[lint-*, build, *-check]", "<test>").unwrap(),
            Expr::List(vec![
                Expr::TargetPattern("lint-*".into()),
                Expr::Ref(vec!["build".into()]),
                Expr::TargetPattern("*-check".into()),
            ])
        );
    }

    #[test]
    fn parse_target_pattern_rejects_arguments() {
        assert!(parse("group lint = [lint-*(tag = \"x\")]", "<test>").is_err());
    }

    #[test]
    fn parse_output() {
        let result = parse("output endpoint = app.endpoint", "<test>").unwrap();
        match &result.statements[0] {
            Statement::Output(o) => {
                assert_eq!(o.name, "endpoint");
                assert_eq!(o.value, Expr::Ref(vec!["app".into(), "endpoint".into()]));
            }
            _ => panic!("expected Output"),
        }
    }

    #[test]
    fn parse_simple_target() {
        let result = parse(r#"server = go.binary { main = "./cmd/server" }"#, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Target(b) => {
                assert_eq!(b.name, "server");
                assert_eq!(b.provider, "go");
                assert_eq!(b.resource, "binary");
                assert!(!b.protected);
                assert_eq!(b.fields.len(), 1);
                assert_eq!(b.fields[0].name, "main");
            }
            _ => panic!("expected Target"),
        }
    }

    #[test]
    fn parse_protected_target() {
        let result = parse(r#"protected db = aws.aurora { cluster = "prod" }"#, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Target(b) => {
                assert!(b.protected);
                assert!(!b.explicit);
                assert_eq!(b.provider, "aws");
                assert_eq!(b.resource, "aurora");
            }
            _ => panic!("expected Target"),
        }
    }

    #[test]
    fn parse_explicit_target() {
        let result = parse(r#"explicit migrate = exec { command = "./migrate" }"#, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Target(b) => {
                assert!(!b.protected);
                assert!(b.explicit);
            }
            _ => panic!("expected Target"),
        }
    }

    #[test]
    fn parse_protected_and_explicit_either_order() {
        for src in [
            r#"protected explicit db = aws.aurora {}"#,
            r#"explicit protected db = aws.aurora {}"#,
        ] {
            let result = parse(src, "<test>").unwrap();
            match &result.statements[0] {
                Statement::Target(b) => {
                    assert!(b.protected, "protected for {src}");
                    assert!(b.explicit, "explicit for {src}");
                }
                _ => panic!("expected Target for {src}"),
            }
        }
    }

    #[test]
    fn parse_large_with_other_modifiers_in_any_order() {
        for src in [
            r#"large build = exec { command = "make" }"#,
            r#"pre explicit large protected build = exec { command = "make" }"#,
            r#"post large protected explicit build = exec { command = "make" }"#,
        ] {
            let result = parse(src, "<test>").unwrap();
            match &result.statements[0] {
                Statement::Target(b) => {
                    assert!(b.large, "large for {src}");
                    assert_eq!(b.name, "build");
                }
                _ => panic!("expected Target for {src}"),
            }
        }
        match &parse(r#"build = exec { command = "make" }"#, "<test>")
            .unwrap()
            .statements[0]
        {
            Statement::Target(b) => assert!(!b.large),
            _ => panic!("expected Target"),
        }
    }

    #[test]
    fn parse_duplicate_modifier_is_error() {
        assert!(parse("protected protected db = aws.aurora {}", "<test>").is_err());
        assert!(parse("explicit explicit db = aws.aurora {}", "<test>").is_err());
        assert!(parse("large large db = aws.aurora {}", "<test>").is_err());
    }

    #[test]
    fn parse_bare_provider_target() {
        let input =
            "docs = exec {\n  command = \"mdbook build\"\n  inputs  = [\"docs/**/*.md\"]\n  output  = \"book/\"\n}";
        let result = parse(input, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Target(b) => {
                assert_eq!(b.provider, "exec");
                assert_eq!(b.resource, "exec");
                assert_eq!(b.fields.len(), 3);
            }
            _ => panic!("expected Target"),
        }
    }

    #[test]
    fn parse_comments() {
        let input = "# This is a comment\nlet x = 42  # inline comment\n# Another comment\nlet y = 10\n";
        let result = parse(input, "<test>").unwrap();
        assert_eq!(result.statements.len(), 2);
    }

    #[test]
    fn parsed_source_records_comments_and_field_boundaries() {
        let input = "# Heading\n\njob = exec {\n  command = \"# literal\" # inline\n  # field note\n  inputs = [1]\n}\n# section\n\nnext = exec {}\n";
        let parsed = parse_with_comments(input, "<test>").unwrap();
        assert_eq!(
            parsed.comments.iter().map(|comment| comment.text).collect::<Vec<_>>(),
            ["# Heading", "# inline", "# field note", "# section"]
        );
        for comment in &parsed.comments {
            assert!(input[comment.offset..].starts_with(comment.text));
        }
        assert_eq!(parsed.statements.len(), 2);
        assert_eq!(parsed.statements[0].fields.len(), 2);
        assert!(input[parsed.statements[0].fields[0].start..].starts_with("command"));
        assert!(input[parsed.statements[0].fields[1].start..].starts_with("inputs"));
        assert!(parsed.statements[0].fields[0].expression.starts_with("\"# literal\""));
    }

    #[test]
    fn parse_escape_sequences() {
        let result = parse(r#"let x = "hello\nworld""#, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Let(l) => {
                assert_eq!(l.value, Expr::Str(vec![StringPart::Literal("hello\nworld".into())]));
            }
            _ => panic!("expected Let"),
        }
    }

    #[test]
    fn parse_exec_target_with_dynamic_inputs() {
        let input = concat!(
            "server = exec {\n",
            "  command = \"go build -o #{output}/server ./cmd/server\"\n",
            "  inputs  = [\"go.mod\", \"go.sum\"]\n",
            "            + exec(\"go list -deps -f '{{.Dir}}/*.go' ./cmd/server/...\") | lines\n",
            "  output  = \"server\"\n",
            "}",
        );
        let result = parse(input, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Target(b) => {
                assert_eq!(b.name, "server");
                assert_eq!(b.fields.len(), 3);
                match &b.fields[1].value {
                    Expr::Add(lhs, rhs) => {
                        assert!(matches!(lhs.as_ref(), Expr::List(_)));
                        assert!(matches!(rhs.as_ref(), Expr::Pipe(..)));
                    }
                    _ => panic!("expected Add, got {:?}", b.fields[1].value),
                }
            }
            _ => panic!("expected Target"),
        }
    }

    #[test]
    fn parse_multistatement_module() {
        let input = concat!(
            "param environment : string\n",
            "param replicas    : number = 1\n",
            "\n",
            "let git_sha = exec(\"git rev-parse --short HEAD\") | trim\n",
            "\n",
            "server = go.binary { main = \"./cmd/server\" }\n",
            "\n",
            "image = docker.image {\n",
            "  tag = \"#{registry}/myapp:#{git_sha}\"\n",
            "}\n",
            "\n",
            "output image_ref = image.ref\n",
            "\n",
            "group build = [server, image]\n",
        );
        let result = parse(input, "<test>").unwrap();
        assert_eq!(result.statements.len(), 7);
    }

    #[test]
    fn parse_string_preserves_leading_whitespace() {
        let result = parse(r#"let x = "  hello  ""#, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Let(l) => {
                assert_eq!(l.value, Expr::Str(vec![StringPart::Literal("  hello  ".into())]));
            }
            _ => panic!("expected Let"),
        }
    }

    #[test]
    fn parse_output_as_variable_name() {
        let result = parse("let x = output", "<test>").unwrap();
        match &result.statements[0] {
            Statement::Let(l) => {
                assert_eq!(l.value, Expr::Ref(vec!["output".into()]));
            }
            _ => panic!("expected Let"),
        }
    }

    #[test]
    fn parse_target_fields_with_commas() {
        let input = r#"a = exec { command = "echo hi", output = "out" }"#;
        let result = parse(input, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Target(b) => {
                assert_eq!(b.fields.len(), 2);
                assert_eq!(b.fields[0].name, "command");
                assert_eq!(b.fields[1].name, "output");
            }
            _ => panic!("expected Target"),
        }
    }

    #[test]
    fn parse_doc_comment_on_group() {
        let input = "# Build everything\ngroup build = [server]\n";
        let result = parse(input, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Group(t) => {
                assert_eq!(t.name, "build");
                assert_eq!(t.doc, Some("Build everything".into()));
            }
            _ => panic!("expected Group"),
        }
    }

    #[test]
    fn parse_doc_comment_on_target() {
        let input = "# The main server binary\nserver = go.binary { main = \"./cmd/server\" }\n";
        let result = parse(input, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Target(b) => {
                assert_eq!(b.name, "server");
                assert_eq!(b.doc, Some("The main server binary".into()));
            }
            _ => panic!("expected Target"),
        }
    }

    #[test]
    fn parse_multiline_doc_comment() {
        let input = "# Build and push\n# the Docker image\ngroup deploy = [image]\n";
        let result = parse(input, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Group(t) => {
                assert_eq!(t.doc, Some("Build and push\nthe Docker image".into()));
            }
            _ => panic!("expected Group"),
        }
    }

    #[test]
    fn parse_no_doc_comment() {
        let input = "group build = [server]\n";
        let result = parse(input, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Group(t) => {
                assert_eq!(t.doc, None);
            }
            _ => panic!("expected Group"),
        }
    }

    #[test]
    fn parse_commented_out_target_not_doc_comment() {
        let input = concat!(
            "# image = docker.image {\n",
            "#   tag = \"bit:latest\"\n",
            "# }\n",
            "\n",
            "# Build debug binary only\n",
            "group debug = [debug]\n",
        );
        let result = parse(input, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Group(t) => {
                assert_eq!(t.doc, Some("Build debug binary only".into()));
            }
            _ => panic!("expected Group"),
        }
    }

    #[test]
    fn parse_heredoc() {
        let input = "let x = <<EOF\nhello\nworld\nEOF\n";
        let result = parse(input, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Let(l) => match &l.value {
                Expr::Str(parts) => {
                    assert_eq!(parts.len(), 1);
                    assert_eq!(parts[0], StringPart::Literal("hello\nworld".into()));
                }
                _ => panic!("expected Str"),
            },
            _ => panic!("expected Let"),
        }
    }

    #[test]
    fn parse_heredoc_strip_indent() {
        let input = "let x = <<-EOF\n    hello\n    world\n  EOF\n";
        let result = parse(input, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Let(l) => match &l.value {
                Expr::Str(parts) => {
                    assert_eq!(parts.len(), 1);
                    assert_eq!(parts[0], StringPart::Literal("hello\nworld".into()));
                }
                _ => panic!("expected Str"),
            },
            _ => panic!("expected Let"),
        }
    }

    #[test]
    fn parse_heredoc_interpolation_preserves_spaces() {
        let input = "let x = <<EOF\n#{name} --version\nEOF\n";
        let result = parse(input, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Let(l) => match &l.value {
                Expr::Str(parts) => {
                    assert_eq!(parts.len(), 2);
                    assert!(matches!(&parts[0], StringPart::Interpolation(_)));
                    assert_eq!(parts[1], StringPart::Literal(" --version".into()));
                }
                _ => panic!("expected Str"),
            },
            _ => panic!("expected Let"),
        }
    }

    #[test]
    fn parse_heredoc_strip_indent_with_interpolation() {
        let input = "let x = <<-EOF\n  #{name} --version\n  #{name} graph\n  EOF\n";
        let result = parse(input, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Let(l) => match &l.value {
                Expr::Str(parts) => {
                    assert_eq!(parts.len(), 4);
                    assert!(matches!(&parts[0], StringPart::Interpolation(_)));
                    assert_eq!(parts[1], StringPart::Literal(" --version\n".into()));
                    assert!(matches!(&parts[2], StringPart::Interpolation(_)));
                    assert_eq!(parts[3], StringPart::Literal(" graph".into()));
                }
                _ => panic!("expected Str"),
            },
            _ => panic!("expected Let"),
        }
    }

    #[test]
    fn parse_heredoc_with_interpolation() {
        let input = "let x = <<EOF\nhello #{name}\nEOF\n";
        let result = parse(input, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Let(l) => match &l.value {
                Expr::Str(parts) => {
                    assert_eq!(parts.len(), 2);
                    assert_eq!(parts[0], StringPart::Literal("hello ".into()));
                    assert!(matches!(&parts[1], StringPart::Interpolation(Expr::Ref(r)) if r == &["name"]));
                }
                _ => panic!("expected Str"),
            },
            _ => panic!("expected Let"),
        }
    }

    #[test]
    fn module_doc_from_leading_comment() {
        let input = "# This is the module description\n\nparam x : string\n";
        let result = parse(input, "<test>").unwrap();
        assert_eq!(result.doc.as_deref(), Some("This is the module description"));
        assert_eq!(result.statements.len(), 1);
    }

    #[test]
    fn module_doc_multiline() {
        let input = "# Line one\n# Line two\n\nlet x = 1\n";
        let result = parse(input, "<test>").unwrap();
        assert_eq!(result.doc.as_deref(), Some("Line one\nLine two"));
    }

    #[test]
    fn no_module_doc_when_attached() {
        // Comment directly before a param (no blank line) attaches to the param
        let input = "# Param doc\nparam x : string\n";
        let result = parse(input, "<test>").unwrap();
        assert_eq!(result.doc, None);
        match &result.statements[0] {
            Statement::Param(p) => assert_eq!(p.doc.as_deref(), Some("Param doc")),
            _ => panic!("expected Param"),
        }
    }

    #[test]
    fn module_doc_with_attached_param_doc() {
        let input = "# Module desc\n\n# Param doc\nparam x : string\n";
        let result = parse(input, "<test>").unwrap();
        assert_eq!(result.doc.as_deref(), Some("Module desc"));
        match &result.statements[0] {
            Statement::Param(p) => assert_eq!(p.doc.as_deref(), Some("Param doc")),
            _ => panic!("expected Param"),
        }
    }

    #[test]
    fn no_module_doc_when_empty() {
        let input = "let x = 1\n";
        let result = parse(input, "<test>").unwrap();
        assert_eq!(result.doc, None);
    }

    #[test]
    fn section_comment_between_targets_not_attached() {
        // A comment separated from the following target by a blank line is
        // a section header, not a doc comment — it should not attach.
        let input = "first = exec { command = \"a\" }\n\n# ── Section ──\n\nsecond = exec { command = \"b\" }\n";
        let result = parse(input, "<test>").unwrap();
        assert_eq!(result.statements.len(), 2);
        match &result.statements[1] {
            Statement::Target(b) => assert_eq!(b.doc, None),
            _ => panic!("expected Target"),
        }
    }

    #[test]
    fn parse_raw_string() {
        let result = parse("let x = 'hello'", "<test>").unwrap();
        match &result.statements[0] {
            Statement::Let(l) => {
                assert_eq!(l.value, Expr::Str(vec![StringPart::Literal("hello".into())]));
            }
            _ => panic!("expected Let"),
        }
    }

    #[test]
    fn raw_string_no_escapes() {
        let result = parse(r"let x = 'hello\nworld'", "<test>").unwrap();
        match &result.statements[0] {
            Statement::Let(l) => {
                assert_eq!(l.value, Expr::Str(vec![StringPart::Literal("hello\\nworld".into())]));
            }
            _ => panic!("expected Let"),
        }
    }

    #[test]
    fn raw_string_no_interpolation() {
        let result = parse("let x = '#{name}'", "<test>").unwrap();
        match &result.statements[0] {
            Statement::Let(l) => {
                assert_eq!(l.value, Expr::Str(vec![StringPart::Literal("#{name}".into())]));
            }
            _ => panic!("expected Let"),
        }
    }

    #[test]
    fn raw_string_with_double_quotes() {
        let result = parse(r#"let x = 'say "hello"'"#, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Let(l) => {
                assert_eq!(l.value, Expr::Str(vec![StringPart::Literal("say \"hello\"".into())]));
            }
            _ => panic!("expected Let"),
        }
    }

    #[test]
    fn raw_string_as_map_key() {
        let result = parse("let x = {'key' = 1}", "<test>").unwrap();
        match &result.statements[0] {
            Statement::Let(l) => match &l.value {
                Expr::Map(fields) => assert_eq!(fields[0].name, "key"),
                _ => panic!("expected Map"),
            },
            _ => panic!("expected Let"),
        }
    }

    #[test]
    fn infer_type_from_exec_call() {
        let result = parse("param x = exec('git rev-parse HEAD')", "<test>").unwrap();
        match &result.statements[0] {
            Statement::Param(p) => assert_eq!(p.typ, Type::String),
            _ => panic!("expected Param"),
        }
    }

    #[test]
    fn infer_parameter_type_through_let_bindings() {
        let result = parse(
            "let head_tag = exec('git describe --tags')\nlet tag = head_tag\nrelease-notes-file(tag = tag, attribution = 'yes') = exec {}",
            "<test>",
        )
        .unwrap();
        let Statement::Target(target) = &result.statements[2] else {
            panic!("expected Target");
        };
        assert_eq!(target.params[0].typ, Type::String);
        assert_eq!(target.params[1].typ, Type::String);
    }

    #[test]
    fn infer_parameter_type_from_prior_param() {
        let result = parse(
            "param tag : string\ngroup publish(name = tag, copy = name) = []",
            "<test>",
        )
        .unwrap();
        let Statement::Group(group) = &result.statements[1] else {
            panic!("expected Group");
        };
        assert_eq!(group.params[0].typ, Type::String);
        assert_eq!(group.params[1].typ, Type::String);
    }

    #[test]
    fn unknown_parameter_default_still_needs_type() {
        let error = parse("job(tag = unknown) = exec {}", "<test>").unwrap_err();
        assert!(error.message.contains("cannot infer parameter type"));
    }

    #[test]
    fn infer_type_from_pipe() {
        let result = parse("param x = exec('cmd') | lines", "<test>").unwrap();
        match &result.statements[0] {
            Statement::Param(p) => assert_eq!(p.typ, Type::List(Box::new(Type::String))),
            _ => panic!("expected Param"),
        }
    }

    #[test]
    fn infer_type_from_pipe_chain() {
        let result = parse("param x = exec('cmd') | trim", "<test>").unwrap();
        match &result.statements[0] {
            Statement::Param(p) => assert_eq!(p.typ, Type::String),
            _ => panic!("expected Param"),
        }
    }

    #[test]
    fn infer_type_from_glob() {
        let result = parse("param x = glob('*.rs')", "<test>").unwrap();
        match &result.statements[0] {
            Statement::Param(p) => assert_eq!(p.typ, Type::List(Box::new(Type::String))),
            _ => panic!("expected Param"),
        }
    }

    #[test]
    fn parse_union_type() {
        let result = parse("param x : string | [string]", "<test>").unwrap();
        match &result.statements[0] {
            Statement::Param(p) => {
                assert_eq!(
                    p.typ,
                    Type::Union(vec![Type::String, Type::List(Box::new(Type::String))])
                );
            }
            _ => panic!("expected Param"),
        }
    }

    #[test]
    fn parse_union_type_three() {
        let result = parse("param x : string | number | bool", "<test>").unwrap();
        match &result.statements[0] {
            Statement::Param(p) => {
                assert_eq!(p.typ, Type::Union(vec![Type::String, Type::Number, Type::Bool]));
            }
            _ => panic!("expected Param"),
        }
    }

    #[test]
    fn parse_single_type_no_union() {
        let result = parse("param x : string", "<test>").unwrap();
        match &result.statements[0] {
            Statement::Param(p) => assert_eq!(p.typ, Type::String),
            _ => panic!("expected Param"),
        }
    }

    #[test]
    fn parse_matrix_target() {
        let input = r#"
param arch = ["amd64", "arm64"]
image[arch] = exec {
  command = "build #{arch}"
  output = "out"
}
"#;
        let result = parse(input, "<test>").unwrap();
        match &result.statements[1] {
            Statement::Target(b) => {
                assert_eq!(b.name, "image");
                assert_eq!(b.matrix_key_names(), vec!["arch"]);
            }
            _ => panic!("expected Target"),
        }
    }

    #[test]
    fn parse_matrix_target_multi_key() {
        let input = r#"
image[arch, region] = exec {
  command = "build"
  output = "out"
}
"#;
        let result = parse(input, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Target(b) => {
                assert_eq!(b.matrix_key_names(), vec!["arch", "region"]);
            }
            _ => panic!("expected Target"),
        }
    }

    #[test]
    fn parse_matrix_key_with_values_expression() {
        let input = r#"
tests[module, package = go.packages("./...", module)] = exec {
  command = "test #{package}"
}
"#;
        let result = parse(input, "<test>").unwrap();
        let Statement::Target(b) = &result.statements[0] else {
            panic!("expected Target");
        };
        assert_eq!(b.matrix_key_names(), vec!["module", "package"]);
        assert_eq!(b.matrix_keys[0].values, None);
        assert!(
            matches!(&b.matrix_keys[1].values, Some(Expr::Call(name, args)) if name == &["go", "packages"] && args.len() == 2)
        );
    }

    #[test]
    fn parse_parameterized_matrix_target_and_slice_call() {
        let source = r#"
build[arch](tag : string) = exec { command = "build #{arch} #{tag}" }
consumer = exec { depends_on = [build["arm64"](tag = "1.2.3")] }
group release = [build["arm64"](tag = "1.2.3")]
"#;
        let module = parse(source, "<test>").unwrap();
        let Statement::Target(build) = &module.statements[0] else {
            panic!("expected target");
        };
        assert_eq!(build.matrix_key_names(), ["arch"]);
        assert_eq!(build.params[0].name, "tag");
        let Statement::Target(consumer) = &module.statements[1] else {
            panic!("expected target");
        };
        let Expr::List(deps) = &consumer.fields[0].value else {
            panic!("expected dependency list");
        };
        assert!(matches!(&deps[0], Expr::TargetCall { name, keys: Some(keys), args, .. }
            if name == "build" && keys.len() == 1 && args[0].name == "tag"));
        let Statement::Group(release) = &module.statements[2] else {
            panic!("expected group");
        };
        assert_eq!(release.members[0].keys.as_ref().unwrap().len(), 1);
    }

    #[test]
    fn parse_target_no_matrix() {
        let input = "a = exec {\n  command = \"build\"\n  output = \"out\"\n}\n";
        let result = parse(input, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Target(b) => assert!(b.matrix_keys.is_empty()),
            _ => panic!("expected Target"),
        }
    }

    #[test]
    fn parse_matrix_ref_quoted() {
        let input = r#"let x = build["amd64", "cachew"].path"#;
        let result = parse(input, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Let(l) => {
                assert_eq!(
                    l.value,
                    Expr::MatrixRef {
                        name: "build".into(),
                        keys: vec![
                            Expr::Str(vec![StringPart::Literal("amd64".into())]),
                            Expr::Str(vec![StringPart::Literal("cachew".into())]),
                        ],
                        fields: vec!["path".into()],
                    }
                );
            }
            _ => panic!("expected Let"),
        }
    }

    #[test]
    fn parse_matrix_ref_single_key() {
        let input = r#"let x = build["amd64"].path"#;
        let result = parse(input, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Let(l) => {
                assert_eq!(
                    l.value,
                    Expr::MatrixRef {
                        name: "build".into(),
                        keys: vec![Expr::Str(vec![StringPart::Literal("amd64".into())])],
                        fields: vec!["path".into()],
                    }
                );
            }
            _ => panic!("expected Let"),
        }
    }

    #[test]
    fn parse_matrix_ref_bare_ident() {
        let input = "let x = build[amd64].path";
        let result = parse(input, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Let(l) => {
                assert_eq!(
                    l.value,
                    Expr::MatrixRef {
                        name: "build".into(),
                        keys: vec![Expr::Ref(vec!["amd64".into()])],
                        fields: vec!["path".into()],
                    }
                );
            }
            _ => panic!("expected Let"),
        }
    }

    #[test]
    fn parse_matrix_ref_typed_keys() {
        let input = r#"let x = build["1", 1, true, 5s].path"#;
        let result = parse(input, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Let(l) => {
                assert_eq!(
                    l.value,
                    Expr::MatrixRef {
                        name: "build".into(),
                        keys: vec![
                            Expr::Str(vec![StringPart::Literal("1".into())]),
                            Expr::Number(1.into()),
                            Expr::Bool(true),
                            Expr::Duration(crate::value::Duration::from_secs(5)),
                        ],
                        fields: vec!["path".into()],
                    }
                );
            }
            _ => panic!("expected Let"),
        }
    }

    #[test]
    fn parse_matrix_ref_reference_key() {
        let input = r#"let x = consumer[crate["core"]].path"#;
        let result = parse(input, "<test>").unwrap();
        match &result.statements[0] {
            Statement::Let(l) => {
                assert_eq!(
                    l.value,
                    Expr::MatrixRef {
                        name: "consumer".into(),
                        keys: vec![Expr::MatrixRef {
                            name: "crate".into(),
                            keys: vec![Expr::Str(vec![StringPart::Literal("core".into())])],
                            fields: vec![],
                        }],
                        fields: vec!["path".into()],
                    }
                );
            }
            _ => panic!("expected Let"),
        }
    }
}
