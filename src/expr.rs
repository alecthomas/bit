use crate::process::CommandExt;
use std::collections::HashMap;
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::ast::{BinOp, Expr, MapEntry, StringPart};
use crate::provider::{FuncSignature, ProviderRegistry};
use crate::schema::SchemaType;
use crate::value::{Map, StructField, StructType, Type, Value, validate_type};

#[derive(Debug, thiserror::Error)]
pub enum EvalError {
    #[error("undefined variable: {0}")]
    UndefinedVar(String),
    #[error("undefined field: {0}")]
    UndefinedField(String),
    #[error("unknown function: {0}")]
    UnknownFunc(String),
    #[error("{name} is a {kind}, not a function")]
    NotAFunction { name: String, kind: SymbolKind },
    #[error("parameterized target call was not materialized: {0}")]
    UnmaterializedTargetCall(String),
    #[error("target wildcard '{0}' cannot be used here; use it as a list element in a target field or group")]
    UnexpandedTargetPattern(String),
    #[error("provider function '{name}' failed: {message}")]
    ProviderFunction { name: String, message: String },
    #[error("type error: {0}")]
    Type(String),
    #[error("wrong number of arguments for {name}: expected {expected}, got {got}")]
    Arity { name: String, expected: usize, got: usize },
    #[error("exec failed: {0}")]
    Exec(String),
    #[error("glob error: {0}")]
    Glob(String),
    #[error("regex error: {0}")]
    Regex(String),
    #[error("shell quoting error: {0}")]
    Shell(String),
    #[error("cannot determine project directory: {0}")]
    ProjectDir(std::io::Error),
}

/// What kind of symbol a name represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymbolKind {
    Param,
    Let,
    Target,
    Provider,
}

impl SymbolKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SymbolKind::Param => "param",
            SymbolKind::Let => "variable",
            SymbolKind::Target => "target",
            SymbolKind::Provider => "provider",
        }
    }
}

impl std::fmt::Display for SymbolKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Scope for variable lookups during expression evaluation.
///
/// Each name carries a [`SymbolKind`] so the loader can detect collisions
/// between params, let bindings, and targets that share a flat namespace.
#[derive(Clone)]
pub struct Scope {
    vars: HashMap<String, (SymbolKind, Value)>,
    providers: Option<ProviderRegistry>,
}

impl Scope {
    pub fn new() -> Self {
        Self {
            vars: HashMap::new(),
            providers: None,
        }
    }

    pub fn with_providers(providers: ProviderRegistry) -> Self {
        Self {
            vars: HashMap::new(),
            providers: Some(providers),
        }
    }

    /// Define a new symbol. Returns `Err(existing_kind)` if the name is
    /// already taken by a different kind of symbol.
    pub fn define(&mut self, name: impl Into<String>, kind: SymbolKind, value: Value) -> Result<(), SymbolKind> {
        let name = name.into();
        if let Some((existing_kind, _)) = self.vars.get(&name) {
            return Err(*existing_kind);
        }
        self.vars.insert(name, (kind, value));
        Ok(())
    }

    /// Overwrite an existing symbol's value without conflict checking.
    /// Used by the engine to fill target placeholders with real outputs.
    pub fn set(&mut self, name: impl Into<String>, value: Value) {
        let name = name.into();
        let kind = self.vars.get(&name).map(|(k, _)| *k).unwrap_or(SymbolKind::Target);
        self.vars.insert(name, (kind, value));
    }

    pub fn get(&self, name: &str) -> Option<&Value> {
        self.vars.get(name).map(|(_, v)| v)
    }

    pub fn kind(&self, name: &str) -> Option<SymbolKind> {
        self.vars.get(name).map(|(k, _)| *k)
    }
}

impl Default for Scope {
    fn default() -> Self {
        Self::new()
    }
}

/// Controls how eval handles missing map fields.
#[derive(Clone, Copy, PartialEq)]
pub enum EvalMode {
    /// Strict: missing fields are errors.
    Strict,
    /// Lenient: missing fields produce `#{ref}` placeholder strings.
    Lenient,
}

/// Evaluate an expression within a scope.
pub fn eval(expr: &Expr, scope: &Scope) -> Result<Value, EvalError> {
    eval_inner(expr, scope, EvalMode::Strict)
}

/// Evaluate an expression in lenient mode — unresolved field references
/// produce `#{target.field}` placeholder strings instead of errors.
pub fn eval_lenient(expr: &Expr, scope: &Scope) -> Result<Value, EvalError> {
    eval_inner(expr, scope, EvalMode::Lenient)
}

fn eval_inner(expr: &Expr, scope: &Scope, mode: EvalMode) -> Result<Value, EvalError> {
    match expr {
        Expr::Str(parts) => eval_string(parts, scope, mode),
        Expr::Number(n) => Ok(Value::Number(n.clone())),
        Expr::Bool(b) => Ok(Value::Bool(*b)),
        Expr::Duration(d) => Ok(Value::Duration(*d)),
        Expr::Null => Ok(Value::Null),
        Expr::List(items) => {
            let values: Result<Vec<_>, _> = items.iter().map(|e| eval_inner(e, scope, mode)).collect();
            Ok(Value::list(values?))
        }
        Expr::Map(fields) => eval_map(fields, scope, mode),
        Expr::Ref(parts) => eval_ref(parts, scope, mode),
        Expr::TargetRef(name) => Ok(Value::TargetRef(name.clone())),
        Expr::TargetPattern(pattern) => Err(EvalError::UnexpandedTargetPattern(pattern.clone())),
        Expr::MatrixRef { name, keys, fields } => {
            let root = eval_matrix_ref_name_inner(name, keys, scope, mode)?;
            let mut parts = Vec::with_capacity(fields.len() + 1);
            parts.push(root);
            parts.extend(fields.iter().cloned());
            eval_ref(&parts, scope, mode)
        }
        Expr::TargetCall { name, .. } => Err(EvalError::UnmaterializedTargetCall(name.clone())),
        Expr::Call(path, args) => {
            let values: Result<Vec<_>, _> = args.iter().map(|e| eval_inner(e, scope, mode)).collect();
            let values = values?;
            if mode == EvalMode::Lenient && values.iter().any(has_placeholder) {
                return Ok(values.into_iter().find(has_placeholder).unwrap());
            }
            call_function(path, &values, scope)
        }
        Expr::Pipe(inner, path, args) => {
            let lhs = eval_inner(inner, scope, mode)?;
            let mut all_args = vec![lhs];
            for arg in args {
                all_args.push(eval_inner(arg, scope, mode)?);
            }
            if mode == EvalMode::Lenient && all_args.iter().any(has_placeholder) {
                return Ok(all_args.into_iter().find(has_placeholder).unwrap());
            }
            call_function(path, &all_args, scope)
        }
        Expr::If(cond, then_val, else_val) => {
            let cond = eval_inner(cond, scope, mode)?;
            match cond {
                Value::Bool(true) => eval_inner(then_val, scope, mode),
                Value::Bool(false) => eval_inner(else_val, scope, mode),
                _ => Err(EvalError::Type("if condition must be bool".into())),
            }
        }
        // `and` and `or` short-circuit: the right operand, which may call
        // `exec()` or be guarded by the left, is evaluated only when the left
        // doesn't decide the result.
        Expr::BinOp(lhs, BinOp::And, rhs) => Ok(Value::Bool(
            eval_bool(lhs, "and", scope, mode)? && eval_bool(rhs, "and", scope, mode)?,
        )),
        Expr::BinOp(lhs, BinOp::Or, rhs) => Ok(Value::Bool(
            eval_bool(lhs, "or", scope, mode)? || eval_bool(rhs, "or", scope, mode)?,
        )),
        Expr::Not(inner) => Ok(Value::Bool(!eval_bool(inner, "not", scope, mode)?)),
        Expr::BinOp(lhs, op, rhs) => {
            let l = eval_inner(lhs, scope, mode)?.into_plain();
            let r = eval_inner(rhs, scope, mode)?.into_plain();
            Ok(Value::Bool(match op {
                BinOp::Eq => l == r,
                BinOp::Ne => l != r,
                BinOp::And | BinOp::Or => unreachable!("logical operators are evaluated above"),
            }))
        }
        Expr::Add(lhs, rhs) => {
            let l = eval_inner(lhs, scope, mode)?.into_plain();
            let r = eval_inner(rhs, scope, mode)?.into_plain();
            match (l, r) {
                (Value::Number(a), Value::Number(b)) => Ok(Value::Number(a + b)),
                (Value::Str(a), Value::Str(b)) => Ok(Value::Str(a + &b)),
                (Value::List(typ, mut a), Value::List(_, b)) => {
                    a.extend(b);
                    Ok(Value::List(typ, a))
                }
                (l, r) => Err(EvalError::Type(format!(
                    "+ requires matching types (two numbers, strings, or lists), got {l} and {r}",
                ))),
            }
        }
    }
}

fn eval_bool(expr: &Expr, operator: &str, scope: &Scope, mode: EvalMode) -> Result<bool, EvalError> {
    match eval_inner(expr, scope, mode)? {
        Value::Bool(value) => Ok(value),
        other => Err(EvalError::Type(format!(
            "{operator} requires bool operands, got {other}"
        ))),
    }
}

pub(crate) fn eval_matrix_ref_name(name: &str, keys: &[Expr], scope: &Scope) -> Result<String, EvalError> {
    eval_matrix_ref_name_inner(name, keys, scope, EvalMode::Strict)
}

fn eval_matrix_ref_name_inner(name: &str, keys: &[Expr], scope: &Scope, mode: EvalMode) -> Result<String, EvalError> {
    let values: Result<Vec<_>, _> = keys.iter().map(|key| eval_inner(key, scope, mode)).collect();
    let values = values?;
    let value_refs: Vec<_> = values.iter().collect();
    Ok(crate::matrix::matrix_key(name, &value_refs))
}

fn eval_string(parts: &[StringPart], scope: &Scope, mode: EvalMode) -> Result<Value, EvalError> {
    let mut result = String::new();
    for part in parts {
        match part {
            StringPart::Literal(s) => result.push_str(s),
            StringPart::Interpolation(expr) => {
                let val = eval_inner(expr, scope, mode)?;
                result.push_str(&val.to_string());
            }
        }
    }
    Ok(Value::Str(result))
}

fn eval_map(fields: &[MapEntry], scope: &Scope, mode: EvalMode) -> Result<Value, EvalError> {
    let mut map = Map::new();
    let mut types = Vec::with_capacity(fields.len());
    for field in fields {
        let value = eval_inner(&field.value, scope, mode)?;
        let typ = match &field.typ {
            Some(typ) if matches!(value, Value::Null) => Type::Optional(Box::new(typ.clone())),
            Some(typ) => {
                validate_type(&value, typ)
                    .map_err(|message| EvalError::Type(format!("map field '{}': {message}", field.name)))?;
                typ.clone()
            }
            None if matches!(value, Value::Null) => Type::Optional(Box::new(Type::String)),
            None => value.value_type(),
        };
        types.push((
            field.name.clone(),
            StructField {
                typ,
                default: None,
                description: None,
            },
        ));
        map.insert(field.name.clone(), value);
    }
    Ok(Value::Struct(
        StructType {
            description: None,
            fields: types,
        },
        map,
    ))
}

fn eval_ref(parts: &[String], scope: &Scope, mode: EvalMode) -> Result<Value, EvalError> {
    let first = &parts[0];
    let root = scope.get(first).ok_or_else(|| EvalError::UndefinedVar(first.clone()))?;

    // Navigate nested map fields: target.field.subfield
    let mut current = root.clone();
    for part in &parts[1..] {
        match current {
            Value::Map(_, map) | Value::Struct(_, map) => match map.get(part).cloned() {
                Some(val) => current = val,
                None if mode == EvalMode::Lenient => {
                    return Ok(Value::Str(format!("#{{{}}}", parts.join("."))));
                }
                None => {
                    return Err(EvalError::UndefinedField(parts.join(".")));
                }
            },
            _ => {
                return Err(EvalError::Type(format!(
                    "cannot access field '{part}' on non-map value"
                )));
            }
        }
    }
    Ok(current)
}

fn has_placeholder(v: &Value) -> bool {
    matches!(v, Value::Str(s) if s.contains("#{"))
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum StringOrList {
    String(String),
    List(Vec<String>),
}

impl SchemaType for StringOrList {
    fn schema_type() -> Type {
        Type::Union(vec![Type::String, Type::List(Box::new(Type::String))])
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum EnvironmentValue {
    String(String),
    Fallback(serde_json::Value),
}

impl SchemaType for EnvironmentValue {
    fn schema_type() -> Type {
        Type::Union(vec![Type::String, Type::Any])
    }
}

impl SchemaType for serde_json::Value {
    fn schema_type() -> Type {
        Type::Any
    }
}

/// Definition of a built-in function/pipe.
struct BuiltinDef {
    func: fn(&[Value]) -> Result<Value, crate::provider::BoxError>,
    // Parser inference keeps its existing, narrower type for polymorphic calls.
    return_type: Type,
    signature: FuncSignature,
}

impl BuiltinDef {
    fn new(
        func: fn(&[Value]) -> Result<Value, crate::provider::BoxError>,
        return_type: Type,
        signature: FuncSignature,
    ) -> Self {
        Self {
            func,
            return_type,
            signature,
        }
    }
}

/// Static registry of all built-in functions and pipes.
fn builtins() -> &'static HashMap<String, BuiltinDef> {
    use std::sync::OnceLock;
    static BUILTINS: OnceLock<HashMap<String, BuiltinDef>> = OnceLock::new();
    BUILTINS.get_or_init(|| {
        [
            BuiltinDef::new(__bit_call_env, Type::String, __bit_signature_env()),
            BuiltinDef::new(__bit_call_exec, Type::String, __bit_signature_exec()),
            BuiltinDef::new(
                __bit_call_glob,
                Type::List(Box::new(Type::String)),
                __bit_signature_glob(),
            ),
            BuiltinDef::new(call_secret, Type::String, __bit_signature_secret()),
            BuiltinDef::new(__bit_call_trim, Type::String, __bit_signature_trim()),
            BuiltinDef::new(
                __bit_call_lines,
                Type::List(Box::new(Type::String)),
                __bit_signature_lines(),
            ),
            BuiltinDef::new(
                __bit_call_split,
                Type::List(Box::new(Type::String)),
                __bit_signature_split(),
            ),
            BuiltinDef::new(__bit_call_shell_join, Type::String, __bit_signature_shell_join()),
            BuiltinDef::new(
                __bit_call_shell_split,
                Type::List(Box::new(Type::String)),
                __bit_signature_shell_split(),
            ),
            BuiltinDef::new(__bit_call_len, Type::Number, __bit_signature_len()),
            BuiltinDef::new(
                __bit_call_seq,
                Type::List(Box::new(Type::Number)),
                __bit_signature_seq(),
            ),
            BuiltinDef::new(
                __bit_call_uniq,
                Type::List(Box::new(Type::String)),
                __bit_signature_uniq(),
            ),
            BuiltinDef::new(__bit_call_basename, Type::String, __bit_signature_basename()),
            BuiltinDef::new(__bit_call_dirname, Type::String, __bit_signature_dirname()),
            BuiltinDef::new(__bit_call_prefix, Type::String, __bit_signature_prefix()),
            BuiltinDef::new(__bit_call_project_dir, Type::String, __bit_signature_project_dir()),
            BuiltinDef::new(__bit_call_suffix, Type::String, __bit_signature_suffix()),
            BuiltinDef::new(__bit_call_trim_prefix, Type::String, __bit_signature_trim_prefix()),
            BuiltinDef::new(__bit_call_trim_suffix, Type::String, __bit_signature_trim_suffix()),
            BuiltinDef::new(__bit_call_sha256, Type::String, __bit_signature_sha256()),
            BuiltinDef::new(
                __bit_call_filter,
                Type::List(Box::new(Type::String)),
                __bit_signature_filter(),
            ),
            BuiltinDef::new(__bit_call_replace, Type::String, __bit_signature_replace()),
        ]
        .into_iter()
        .map(|def| (def.signature.name.clone(), def))
        .collect()
    })
}

pub fn builtin_functions() -> Vec<FuncSignature> {
    let mut functions: Vec<_> = builtins().values().map(|def| def.signature.clone()).collect();
    functions.sort_by(|a, b| a.name.cmp(&b.name));
    functions
}

/// Look up the return type of a built-in function or pipe.
pub fn builtin_return_type(name: &str) -> Option<Type> {
    builtins().get(name).map(|b| b.return_type.clone())
}

/// A function a call's path resolves to.
enum Function<'a> {
    Builtin(&'a str),
    Provider {
        providers: &'a ProviderRegistry,
        provider: &'a str,
        signature: FuncSignature,
    },
}

/// Resolve a call's path like a reference, one name at a time.
/// Built-ins and providers share the config's namespace; declared names win.
fn resolve_function<'a>(path: &'a [String], scope: &'a Scope) -> Result<Function<'a>, EvalError> {
    let unknown = || EvalError::UnknownFunc(path.join("."));
    let Some((name, members)) = path.split_first() else {
        return Err(unknown());
    };
    if let Some(kind) = scope.kind(name) {
        return Err(EvalError::NotAFunction {
            name: name.clone(),
            kind,
        });
    }
    if builtins().contains_key(name) {
        return match members {
            [] => Ok(Function::Builtin(name)),
            _ => Err(unknown()),
        };
    }
    let providers = scope.providers.as_ref().ok_or_else(unknown)?;
    if !providers.contains(name) {
        return Err(unknown());
    }
    match members {
        [] => Err(EvalError::NotAFunction {
            name: name.clone(),
            kind: SymbolKind::Provider,
        }),
        [function] => providers
            .provider_functions(name)
            .into_iter()
            .find(|signature| signature.name == *function)
            .map(|signature| Function::Provider {
                providers,
                provider: name,
                signature,
            })
            .ok_or_else(unknown),
        _ => Err(unknown()),
    }
}

/// Look up the declared return type of the function a call's path names.
/// Unlike [`builtin_return_type`], this keeps a polymorphic builtin's full type.
pub fn function_return_type(path: &[String], scope: &Scope) -> Option<Type> {
    match resolve_function(path, scope).ok()? {
        Function::Builtin(name) => builtins().get(name).map(|def| def.signature.returns.clone()),
        Function::Provider { signature, .. } => Some(signature.returns),
    }
}

fn call_builtin(name: &str, args: &[Value]) -> Result<Value, EvalError> {
    let def = builtins()
        .get(name)
        .ok_or_else(|| EvalError::UnknownFunc(name.into()))?;
    let required = def
        .signature
        .params
        .iter()
        .take_while(|(_, field)| !matches!(field.typ, Type::Optional(_)))
        .count();
    if args.len() < required || args.len() > def.signature.params.len() {
        return Err(EvalError::Arity {
            name: name.into(),
            expected: required,
            got: args.len(),
        });
    }
    (def.func)(args).map_err(|error| match error.downcast::<EvalError>() {
        Ok(error) => *error,
        Err(error) => EvalError::Type(error.to_string()),
    })
}

fn call_function(path: &[String], args: &[Value], scope: &Scope) -> Result<Value, EvalError> {
    match resolve_function(path, scope)? {
        Function::Builtin(name) => call_builtin(name, args),
        Function::Provider {
            providers,
            provider,
            signature,
        } => providers
            .call_function(provider, &signature.name, args)
            .map_err(|source| EvalError::ProviderFunction {
                name: path.join("."),
                message: source.to_string(),
            }),
    }
}

/// Read an environment variable, with an optional fallback.
#[bit_derive::provider_function]
fn env(name: String, default: Option<serde_json::Value>) -> Result<EnvironmentValue, EvalError> {
    match std::env::var(&name) {
        Ok(value) => Ok(EnvironmentValue::String(value)),
        Err(_) => default
            .map(EnvironmentValue::Fallback)
            .ok_or_else(|| EvalError::Exec(format!("environment variable '{name}' not set"))),
    }
}

/// Run a shell command and return stdout.
#[bit_derive::provider_function]
fn exec(command: String) -> Result<String, EvalError> {
    let output = Command::new("sh")
        .arg("-c")
        .arg(&command)
        .logged_output()
        .map_err(|e| EvalError::Exec(format!("failed to run '{command}': {e}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(EvalError::Exec(format!("command '{command}' failed: {stderr}")));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Expand a filesystem glob.
#[bit_derive::provider_function]
fn glob(pattern: String) -> Result<Vec<String>, EvalError> {
    let paths = glob::glob(&pattern).map_err(|e| EvalError::Glob(format!("invalid pattern '{pattern}': {e}")))?;
    let mut result = Vec::new();
    for entry in paths {
        match entry {
            Ok(path) => result.push(path.to_string_lossy().into_owned()),
            Err(e) => return Err(EvalError::Glob(e.to_string())),
        }
    }
    Ok(result)
}

/// Return the absolute directory containing BUILD.bit.
#[bit_derive::provider_function]
fn project_dir() -> Result<String, EvalError> {
    // Relies on the invariant documented on `find_and_chdir_project_root`:
    // bit changes into the BUILD.bit directory once and never again.
    let dir = std::env::current_dir().map_err(EvalError::ProjectDir)?;
    Ok(dir.to_string_lossy().into_owned())
}

/// Read a secret by name. `bit` shows the secret as this call, never its value. A secret cannot be passed as a target or group argument.
#[bit_derive::provider_function]
fn secret(name: String) -> Result<String, EvalError> {
    // Fall back to env var for now
    std::env::var(&name).map_err(|_| EvalError::Exec(format!("secret '{name}' not found")))
}

/// Call [`secret`], keeping the name as the secret's key. The generated
/// adapter returns a plain string, which would lose it.
fn call_secret(args: &[Value]) -> Result<Value, crate::provider::BoxError> {
    let value = __bit_call_secret(args)?;
    match (args.first().and_then(Value::as_str), value) {
        (Some(key), Value::Str(value)) => Ok(Value::Secret {
            key: key.to_owned(),
            value,
        }),
        _ => Err("secret returned a non-string value".into()),
    }
}

/// Trim whitespace from a string or each string in a list.
#[bit_derive::provider_function]
fn trim(value: StringOrList) -> Result<StringOrList, EvalError> {
    Ok(match value {
        StringOrList::String(value) => StringOrList::String(value.trim().to_owned()),
        StringOrList::List(values) => {
            StringOrList::List(values.into_iter().map(|value| value.trim().to_owned()).collect())
        }
    })
}

/// Split a string into nonempty lines.
#[bit_derive::provider_function]
fn lines(value: String) -> Result<Vec<String>, EvalError> {
    Ok(value.lines().filter(|l| !l.is_empty()).map(str::to_owned).collect())
}

/// Split a string by a separator.
#[bit_derive::provider_function]
fn split(value: String, separator: String) -> Result<Vec<String>, EvalError> {
    Ok(value.split(&separator).map(str::to_owned).collect())
}

/// Quote a string, or each string in a list, as POSIX shell words joined by spaces.
#[bit_derive::provider_function]
fn shell_join(value: StringOrList) -> Result<String, EvalError> {
    let words = match value {
        StringOrList::String(value) => vec![value],
        StringOrList::List(values) => values,
    };
    shlex::try_join(words.iter().map(String::as_str)).map_err(|e| EvalError::Shell(e.to_string()))
}

/// Split a POSIX shell string into its unquoted words.
#[bit_derive::provider_function]
fn shell_split(value: String) -> Result<Vec<String>, EvalError> {
    shlex::split(&value).ok_or_else(|| EvalError::Shell(format!("unbalanced quotes or trailing escape in {value:?}")))
}

/// Count the items in a list, the fields in a map, or the characters in a string.
#[bit_derive::provider_function]
fn len(value: serde_json::Value) -> Result<usize, EvalError> {
    match value {
        serde_json::Value::Array(items) => Ok(items.len()),
        serde_json::Value::Object(fields) => Ok(fields.len()),
        serde_json::Value::String(s) => Ok(s.chars().count()),
        other => Err(EvalError::Type(format!(
            "len requires a list, map or string, got {other}"
        ))),
    }
}

/// Count from start to finish by step (default 1), including finish if a step lands on it. A negative step counts down. With one argument, count from 1 to it.
#[bit_derive::provider_function]
fn seq(start: i64, finish: Option<i64>, step: Option<i64>) -> Result<Vec<i64>, EvalError> {
    let (start, finish) = match finish {
        Some(finish) => (start, finish),
        None => (1, start),
    };
    let step = step.unwrap_or(1);
    if step == 0 {
        return Err(EvalError::Type("seq step cannot be 0".into()));
    }
    let mut numbers = Vec::new();
    let mut n = start;
    while (step > 0 && n <= finish) || (step < 0 && n >= finish) {
        numbers.push(n);
        let Some(next) = n.checked_add(step) else { break };
        n = next;
    }
    Ok(numbers)
}

/// Deduplicate a list while preserving order.
#[bit_derive::provider_function]
fn uniq(list: Vec<serde_json::Value>) -> Result<Vec<serde_json::Value>, EvalError> {
    let mut seen = Vec::new();
    for item in list {
        if !seen.contains(&item) {
            seen.push(item);
        }
    }
    Ok(seen)
}

/// Extract file names from a path or list of paths.
#[bit_derive::provider_function]
fn basename(path: StringOrList) -> Result<StringOrList, EvalError> {
    let basename = |path: String| {
        std::path::Path::new(&path)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    Ok(match path {
        StringOrList::String(path) => StringOrList::String(basename(path)),
        StringOrList::List(paths) => StringOrList::List(paths.into_iter().map(basename).collect()),
    })
}

/// Extract directories from a path or list of paths.
#[bit_derive::provider_function]
fn dirname(path: StringOrList) -> Result<StringOrList, EvalError> {
    let dirname = |path: String| {
        std::path::Path::new(&path)
            .parent()
            .map(|dir| dir.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    Ok(match path {
        StringOrList::String(path) => StringOrList::String(dirname(path)),
        StringOrList::List(paths) => StringOrList::List(paths.into_iter().map(dirname).collect()),
    })
}

/// Prepend text to a string or each string in a list.
#[bit_derive::provider_function]
fn prefix(value: StringOrList, text: String) -> Result<StringOrList, EvalError> {
    Ok(match value {
        StringOrList::String(value) => StringOrList::String(format!("{text}{value}")),
        StringOrList::List(values) => {
            StringOrList::List(values.into_iter().map(|value| format!("{text}{value}")).collect())
        }
    })
}

/// Append text to a string or each string in a list.
#[bit_derive::provider_function]
fn suffix(value: StringOrList, text: String) -> Result<StringOrList, EvalError> {
    Ok(match value {
        StringOrList::String(value) => StringOrList::String(format!("{value}{text}")),
        StringOrList::List(values) => {
            StringOrList::List(values.into_iter().map(|value| format!("{value}{text}")).collect())
        }
    })
}

/// Remove a leading prefix from a string or each string in a list, if present.
#[bit_derive::provider_function]
fn trim_prefix(value: StringOrList, text: String) -> Result<StringOrList, EvalError> {
    let trim = |value: String| value.strip_prefix(text.as_str()).map(str::to_owned).unwrap_or(value);
    Ok(match value {
        StringOrList::String(value) => StringOrList::String(trim(value)),
        StringOrList::List(values) => StringOrList::List(values.into_iter().map(trim).collect()),
    })
}

/// Remove a trailing suffix from a string or each string in a list, if present.
#[bit_derive::provider_function]
fn trim_suffix(value: StringOrList, text: String) -> Result<StringOrList, EvalError> {
    let trim = |value: String| value.strip_suffix(text.as_str()).map(str::to_owned).unwrap_or(value);
    Ok(match value {
        StringOrList::String(value) => StringOrList::String(trim(value)),
        StringOrList::List(values) => StringOrList::List(values.into_iter().map(trim).collect()),
    })
}

/// Hash a string with SHA-256.
#[bit_derive::provider_function]
fn sha256(value: String) -> Result<String, EvalError> {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(value.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    Ok(hex)
}

fn compile_regex(pattern: &str) -> Result<regex::Regex, EvalError> {
    regex::Regex::new(pattern).map_err(|e| EvalError::Regex(format!("invalid pattern '{pattern}': {e}")))
}

/// Keep the strings in a list that match a regular expression.
#[bit_derive::provider_function]
fn filter(list: Vec<String>, pattern: String) -> Result<Vec<String>, EvalError> {
    let re = compile_regex(&pattern)?;
    Ok(list.into_iter().filter(|value| re.is_match(value)).collect())
}

/// Replace every regular expression match in a string or each string in a list. The replacement may reference capture groups as `$1` or `${name}`.
#[bit_derive::provider_function]
fn replace(value: StringOrList, pattern: String, replacement: String) -> Result<StringOrList, EvalError> {
    let re = compile_regex(&pattern)?;
    let replace = |value: String| re.replace_all(&value, replacement.as_str()).into_owned();
    Ok(match value {
        StringOrList::String(value) => StringOrList::String(replace(value)),
        StringOrList::List(values) => StringOrList::List(values.into_iter().map(replace).collect()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::StringPart;
    use crate::provider::{BoxError, DynResource, FuncSignature, Provider};

    struct FunctionProvider;

    impl Provider for FunctionProvider {
        fn name(&self) -> &str {
            "example"
        }

        fn resources(&self) -> Vec<Box<dyn DynResource>> {
            vec![]
        }

        fn functions(&self) -> Vec<FuncSignature> {
            vec![FuncSignature {
                name: "echo".into(),
                description: None,
                params: vec![(
                    "value".into(),
                    StructField {
                        typ: Type::Any,
                        default: None,
                        description: None,
                    },
                )],
                returns: Type::Any,
            }]
        }

        fn call_function(&self, name: &str, args: &[Value]) -> Result<Value, BoxError> {
            if name != "echo" || args.len() != 1 {
                return Err("unexpected function call".into());
            }
            Ok(args[0].clone())
        }
    }

    #[test]
    fn eval_int() {
        let scope = Scope::new();
        assert_eq!(
            eval(&Expr::Number(42.into()), &scope).unwrap(),
            Value::Number(42.into())
        );
    }

    #[test]
    fn eval_bool() {
        let scope = Scope::new();
        assert_eq!(eval(&Expr::Bool(true), &scope).unwrap(), Value::Bool(true));
    }

    #[test]
    fn eval_provider_function() {
        let mut providers = ProviderRegistry::new();
        providers.register(Box::new(FunctionProvider));
        let scope = Scope::with_providers(providers);
        let expression = Expr::Call(
            vec!["example".into(), "echo".into()],
            vec![Expr::Str(vec![StringPart::Literal("value".into())])],
        );

        assert_eq!(eval(&expression, &scope).unwrap(), Value::Str("value".into()));
    }

    #[test]
    fn eval_pipe_into_provider_function() {
        let mut providers = ProviderRegistry::new();
        providers.register(Box::new(FunctionProvider));
        let scope = Scope::with_providers(providers);
        let expression = Expr::Pipe(
            Box::new(Expr::Str(vec![StringPart::Literal("value".into())])),
            vec!["example".into(), "echo".into()],
            vec![],
        );

        assert_eq!(eval(&expression, &scope).unwrap(), Value::Str("value".into()));
    }

    fn call_error(path: &[&str], scope: &Scope) -> String {
        let path = path.iter().map(|name| (*name).to_owned()).collect();
        eval(&Expr::Call(path, vec![]), scope).unwrap_err().to_string()
    }

    #[test]
    fn declared_name_hides_builtin_function() {
        let mut scope = Scope::new();
        scope
            .define("env", SymbolKind::Param, Value::Str("prod".into()))
            .unwrap();

        assert_eq!(call_error(&["env"], &scope), "env is a param, not a function");
    }

    #[test]
    fn provider_is_not_a_function() {
        let mut providers = ProviderRegistry::new();
        providers.register(Box::new(FunctionProvider));
        let scope = Scope::with_providers(providers);

        assert_eq!(
            call_error(&["example"], &scope),
            "example is a provider, not a function"
        );
    }

    #[test]
    fn unresolved_function_paths_are_unknown() {
        let mut providers = ProviderRegistry::new();
        providers.register(Box::new(FunctionProvider));
        let scope = Scope::with_providers(providers);

        for path in [
            &["example", "missing"][..],
            &["example", "echo", "more"],
            &["trim", "more"],
            &["missing", "echo"],
        ] {
            assert_eq!(
                call_error(path, &scope),
                format!("unknown function: {}", path.join("."))
            );
        }
    }

    #[test]
    fn eval_null() {
        let scope = Scope::new();
        assert_eq!(eval(&Expr::Null, &scope).unwrap(), Value::Null);
    }

    #[test]
    fn eval_plain_string() {
        let scope = Scope::new();
        let expr = Expr::Str(vec![StringPart::Literal("hello".into())]);
        assert_eq!(eval(&expr, &scope).unwrap(), Value::Str("hello".into()));
    }

    #[test]
    fn eval_interpolated_string() {
        let mut scope = Scope::new();
        scope.set("name", Value::Str("world".into()));
        let expr = Expr::Str(vec![
            StringPart::Literal("hello ".into()),
            StringPart::Interpolation(Expr::Ref(vec!["name".into()])),
        ]);
        assert_eq!(eval(&expr, &scope).unwrap(), Value::Str("hello world".into()));
    }

    #[test]
    fn eval_variable_ref() {
        let mut scope = Scope::new();
        scope.set("x", Value::Number(10.into()));
        assert_eq!(
            eval(&Expr::Ref(vec!["x".into()]), &scope).unwrap(),
            Value::Number(10.into())
        );
    }

    #[test]
    fn eval_undefined_var() {
        let scope = Scope::new();
        assert!(eval(&Expr::Ref(vec!["missing".into()]), &scope).is_err());
    }

    #[test]
    fn eval_dotted_ref() {
        let mut scope = Scope::new();
        let mut inner = Map::new();
        inner.insert("path".into(), Value::Str("/bin/server".into()));
        scope.set("server", Value::strct(inner));
        let expr = Expr::Ref(vec!["server".into(), "path".into()]);
        assert_eq!(eval(&expr, &scope).unwrap(), Value::Str("/bin/server".into()));
    }

    #[test]
    fn eval_matrix_ref_key_reference() {
        let mut scope = Scope::new();
        scope.set("selected_arch", Value::Str("amd64".into()));
        let mut outputs = Map::new();
        outputs.insert("path".into(), Value::Str("/bin/server".into()));
        scope.set(r#"build["amd64"]"#, Value::strct(outputs));
        let expression = Expr::MatrixRef {
            name: "build".into(),
            keys: vec![Expr::Ref(vec!["selected_arch".into()])],
            fields: vec!["path".into()],
        };

        assert_eq!(eval(&expression, &scope).unwrap(), Value::Str("/bin/server".into()));
    }

    #[test]
    fn eval_matrix_ref_preserves_target_ref_key() {
        let mut scope = Scope::new();
        scope.set("dependency", Value::TargetRef(r#"crate["core"]"#.into()));
        scope.set(r#"consumer[crate["core"]]"#, Value::strct(Map::new()));
        let expression = Expr::MatrixRef {
            name: "consumer".into(),
            keys: vec![Expr::Ref(vec!["dependency".into()])],
            fields: vec![],
        };

        assert_eq!(eval(&expression, &scope).unwrap(), Value::strct(Map::new()));
    }

    #[test]
    fn eval_missing_field_strict_errors() {
        let mut scope = Scope::new();
        scope.set("image", Value::strct(Map::new()));
        let expr = Expr::Ref(vec!["image".into(), "ref".into()]);
        let err = eval(&expr, &scope).unwrap_err();
        assert!(matches!(err, EvalError::UndefinedField(ref s) if s == "image.ref"));
    }

    #[test]
    fn eval_missing_field_lenient_placeholder() {
        let mut scope = Scope::new();
        scope.set("image", Value::strct(Map::new()));
        let expr = Expr::Ref(vec!["image".into(), "ref".into()]);
        assert_eq!(eval_lenient(&expr, &scope).unwrap(), Value::Str("#{image.ref}".into()));
    }

    #[test]
    fn eval_missing_field_lenient_in_string() {
        let mut scope = Scope::new();
        scope.set("image", Value::strct(Map::new()));
        let expr = Expr::Str(vec![
            StringPart::Literal("docker run ".into()),
            StringPart::Interpolation(Expr::Ref(vec!["image".into(), "ref".into()])),
        ]);
        assert_eq!(
            eval_lenient(&expr, &scope).unwrap(),
            Value::Str("docker run #{image.ref}".into())
        );
    }

    #[test]
    fn eval_call_with_placeholder_lenient_propagates() {
        let mut scope = Scope::new();
        scope.set("debug", Value::strct(Map::new()));
        let expr = Expr::Call(
            vec!["exec".into()],
            vec![Expr::Str(vec![
                StringPart::Interpolation(Expr::Ref(vec!["debug".into(), "path".into()])),
                StringPart::Literal(" --schema".into()),
            ])],
        );
        let result = eval_lenient(&expr, &scope).unwrap();
        assert_eq!(result, Value::Str("#{debug.path} --schema".into()));
    }

    #[test]
    fn eval_pipe_with_placeholder_lenient_propagates() {
        let mut scope = Scope::new();
        scope.set("debug", Value::strct(Map::new()));
        let expr = Expr::Pipe(
            Box::new(Expr::Call(
                vec!["exec".into()],
                vec![Expr::Str(vec![
                    StringPart::Interpolation(Expr::Ref(vec!["debug".into(), "path".into()])),
                    StringPart::Literal(" --schema".into()),
                ])],
            )),
            vec!["sha256".into()],
            vec![],
        );
        let result = eval_lenient(&expr, &scope).unwrap();
        assert_eq!(result, Value::Str("#{debug.path} --schema".into()));
    }

    #[test]
    fn eval_list() {
        let scope = Scope::new();
        let expr = Expr::List(vec![Expr::Number(1.into()), Expr::Number(2.into())]);
        assert_eq!(
            eval(&expr, &scope).unwrap(),
            Value::list(vec![Value::Number(1.into()), Value::Number(2.into())])
        );
    }

    #[test]
    fn eval_map() {
        let scope = Scope::new();
        let expr = Expr::Map(vec![
            MapEntry {
                name: "a".into(),
                typ: None,
                value: Expr::Number(1.into()),
            },
            MapEntry {
                name: "b".into(),
                typ: None,
                value: Expr::Number(2.into()),
            },
        ]);
        let result = eval(&expr, &scope).unwrap();
        match result {
            Value::Struct(st, m) => {
                assert_eq!(m.get("a"), Some(&Value::Number(1.into())));
                assert_eq!(m.get("b"), Some(&Value::Number(2.into())));
                assert_eq!(st.field("a").unwrap().typ, Type::Number);
            }
            _ => panic!("expected Struct"),
        }
    }

    #[test]
    fn eval_map_accepts_mixed_value_types() {
        let expr = Expr::Map(vec![
            MapEntry {
                name: "name".into(),
                typ: Some(Type::String),
                value: Expr::Str(vec![StringPart::Literal("Bob".into())]),
            },
            MapEntry {
                name: "age".into(),
                typ: Some(Type::Number),
                value: Expr::Null,
            },
        ]);
        let value = eval(&expr, &Scope::new()).unwrap();
        let Value::Struct(st, map) = &value else {
            panic!("expected Struct");
        };
        assert_eq!(map.get("age"), Some(&Value::Null));
        assert_eq!(st.field("name").unwrap().typ, Type::String);
        assert_eq!(st.field("age").unwrap().typ, Type::Optional(Box::new(Type::Number)));
        assert!(validate_type(&value, &value.value_type()).is_ok());
        assert_eq!(eval(&value.to_expr(), &Scope::new()).unwrap(), value);
    }

    #[test]
    fn eval_map_rejects_invalid_annotated_value() {
        let expr = Expr::Map(vec![MapEntry {
            name: "more".into(),
            typ: Some(Type::List(Box::new(Type::Number))),
            value: Expr::List(vec![Expr::Number(3.into()), Expr::Bool(true)]),
        }]);
        let error = eval(&expr, &Scope::new()).unwrap_err();
        assert!(
            matches!(error, EvalError::Type(message) if message == "map field 'more': [1]: expected number, got bool")
        );
    }

    #[test]
    fn eval_map_accepts_unannotated_mixed_values() {
        let expr = Expr::Map(vec![
            MapEntry {
                name: "count".into(),
                typ: None,
                value: Expr::Number(2.into()),
            },
            MapEntry {
                name: "enabled".into(),
                typ: None,
                value: Expr::Bool(true),
            },
            MapEntry {
                name: "unset".into(),
                typ: None,
                value: Expr::Null,
            },
        ]);
        let value = eval(&expr, &Scope::new()).unwrap();
        assert!(validate_type(&value, &value.value_type()).is_ok());
        let Value::Struct(st, _) = value else {
            panic!("expected Struct")
        };
        assert_eq!(st.field("count").unwrap().typ, Type::Number);
        assert_eq!(st.field("enabled").unwrap().typ, Type::Bool);
        assert_eq!(st.field("unset").unwrap().typ, Type::Optional(Box::new(Type::String)));
    }

    #[test]
    fn eval_if_true() {
        let scope = Scope::new();
        let expr = Expr::If(
            Box::new(Expr::Bool(true)),
            Box::new(Expr::Number(1.into())),
            Box::new(Expr::Number(2.into())),
        );
        assert_eq!(eval(&expr, &scope).unwrap(), Value::Number(1.into()));
    }

    #[test]
    fn eval_if_false() {
        let scope = Scope::new();
        let expr = Expr::If(
            Box::new(Expr::Bool(false)),
            Box::new(Expr::Number(1.into())),
            Box::new(Expr::Number(2.into())),
        );
        assert_eq!(eval(&expr, &scope).unwrap(), Value::Number(2.into()));
    }

    #[test]
    fn eval_grouped_conditionals_concatenate() {
        let expr = crate::parser::parse_expr(
            r#"(if package == "" then ["--workspace"] else []) + (if filter == "" then [] else ["--", filter])"#,
            "<test>",
        )
        .unwrap();
        let flags = |package: &str, filter: &str| {
            let mut scope = Scope::new();
            scope.set("package", Value::Str(package.into()));
            scope.set("filter", Value::Str(filter.into()));
            match eval(&expr, &scope).unwrap() {
                Value::List(_, items) => items.iter().map(ToString::to_string).collect::<Vec<_>>(),
                other => panic!("expected list, got {other:?}"),
            }
        };
        assert_eq!(flags("", ""), ["--workspace"]);
        assert_eq!(flags("bit", "parse"), ["--", "parse"]);
        assert_eq!(flags("", "parse"), ["--workspace", "--", "parse"]);
    }

    #[test]
    fn eval_logical_operators() {
        let eval_source = |source: &str| {
            let mut scope = Scope::new();
            scope.set("yes", Value::Bool(true));
            scope.set("no", Value::Bool(false));
            scope.set("text", Value::Str("x".into()));
            eval(&crate::parser::parse_expr(source, "<test>").unwrap(), &scope)
        };
        for (source, expected) in [
            ("yes and yes", true),
            ("yes and no", false),
            ("no or yes", true),
            ("no or no", false),
            ("not no", true),
            ("not yes or text == 'x'", true),
            ("text != 'x' or not (yes and no)", true),
        ] {
            assert_eq!(eval_source(source).unwrap(), Value::Bool(expected), "{source}");
        }
        // The right operand isn't evaluated when the left decides the result.
        assert_eq!(eval_source("no and missing").unwrap(), Value::Bool(false));
        assert_eq!(eval_source("yes or text").unwrap(), Value::Bool(true));
        assert!(eval_source("yes and missing").is_err());
        assert!(eval_source("text and yes").is_err());
        assert!(eval_source("no or text").is_err());
        assert!(eval_source("not text").is_err());
    }

    #[test]
    fn eval_eq() {
        let scope = Scope::new();
        let expr = Expr::BinOp(
            Box::new(Expr::Number(1.into())),
            BinOp::Eq,
            Box::new(Expr::Number(1.into())),
        );
        assert_eq!(eval(&expr, &scope).unwrap(), Value::Bool(true));
    }

    #[test]
    fn eval_ne() {
        let scope = Scope::new();
        let expr = Expr::BinOp(
            Box::new(Expr::Number(1.into())),
            BinOp::Ne,
            Box::new(Expr::Number(2.into())),
        );
        assert_eq!(eval(&expr, &scope).unwrap(), Value::Bool(true));
    }

    #[test]
    fn eval_number_add() {
        let scope = Scope::new();
        let expr = Expr::Add(Box::new(Expr::Number(1.into())), Box::new(Expr::Number(2.into())));
        assert_eq!(eval(&expr, &scope).unwrap(), Value::Number(3.into()));
    }

    #[test]
    fn eval_string_add() {
        let scope = Scope::new();
        let expr = Expr::Add(
            Box::new(Expr::Str(vec![StringPart::Literal("hello ".into())])),
            Box::new(Expr::Str(vec![StringPart::Literal("world".into())])),
        );
        assert_eq!(eval(&expr, &scope).unwrap(), Value::Str("hello world".into()));
    }

    #[test]
    fn eval_add_type_mismatch() {
        let scope = Scope::new();
        let expr = Expr::Add(
            Box::new(Expr::Number(1.into())),
            Box::new(Expr::Str(vec![StringPart::Literal("x".into())])),
        );
        assert!(eval(&expr, &scope).is_err());
    }

    #[test]
    fn eval_list_add() {
        let scope = Scope::new();
        let expr = Expr::Add(
            Box::new(Expr::List(vec![Expr::Number(1.into())])),
            Box::new(Expr::List(vec![Expr::Number(2.into())])),
        );
        assert_eq!(
            eval(&expr, &scope).unwrap(),
            Value::list(vec![Value::Number(1.into()), Value::Number(2.into())])
        );
    }

    #[test]
    fn eval_exec() {
        let scope = Scope::new();
        let expr = Expr::Call(
            vec!["exec".into()],
            vec![Expr::Str(vec![StringPart::Literal("echo hello".into())])],
        );
        assert_eq!(eval(&expr, &scope).unwrap(), Value::Str("hello\n".into()));
    }

    #[test]
    fn eval_trim() {
        let scope = Scope::new();
        let expr = Expr::Pipe(
            Box::new(Expr::Str(vec![StringPart::Literal("  hello  ".into())])),
            vec!["trim".into()],
            vec![],
        );
        assert_eq!(eval(&expr, &scope).unwrap(), Value::Str("hello".into()));
    }

    #[test]
    fn eval_lines() {
        let scope = Scope::new();
        let expr = Expr::Pipe(
            Box::new(Expr::Str(vec![StringPart::Literal("a\nb\n\nc".into())])),
            vec!["lines".into()],
            vec![],
        );
        assert_eq!(
            eval(&expr, &scope).unwrap(),
            Value::list(vec![
                Value::Str("a".into()),
                Value::Str("b".into()),
                Value::Str("c".into()),
            ])
        );
    }

    #[test]
    fn eval_split() {
        let scope = Scope::new();
        let expr = Expr::Pipe(
            Box::new(Expr::Str(vec![StringPart::Literal("a:b:c".into())])),
            vec!["split".into()],
            vec![Expr::Str(vec![StringPart::Literal(":".into())])],
        );
        assert_eq!(
            eval(&expr, &scope).unwrap(),
            Value::list(vec![
                Value::Str("a".into()),
                Value::Str("b".into()),
                Value::Str("c".into()),
            ])
        );
    }

    #[test]
    fn eval_len() {
        let scope = Scope::new();
        let len = |value: Expr| eval(&Expr::Call(vec!["len".into()], vec![value]), &scope);
        let s = |text: &str| Expr::Str(vec![StringPart::Literal(text.into())]);
        assert_eq!(
            len(Expr::List(vec![s("a"), s("b"), s("c")])).unwrap(),
            Value::Number(3.into())
        );
        assert_eq!(len(Expr::List(vec![])).unwrap(), Value::Number(0.into()));
        assert_eq!(len(s("héllo")).unwrap(), Value::Number(5.into()));
        assert_eq!(len(s("")).unwrap(), Value::Number(0.into()));
        let map = Expr::Map(vec![
            MapEntry {
                name: "a".into(),
                typ: None,
                value: s("1"),
            },
            MapEntry {
                name: "b".into(),
                typ: None,
                value: s("2"),
            },
        ]);
        assert_eq!(len(map).unwrap(), Value::Number(2.into()));
        assert!(
            len(Expr::Number(4.into()))
                .unwrap_err()
                .to_string()
                .contains("len requires a list, map or string")
        );
    }

    #[test]
    fn eval_seq() {
        let scope = Scope::new();
        let seq = |args: &[i64]| {
            let args = args.iter().map(|&n| Expr::Number(n.into())).collect();
            eval(&Expr::Call(vec!["seq".into()], args), &scope)
        };
        let numbers = |ns: &[i64]| Value::List(Type::Number, ns.iter().map(|&n| Value::Number(n.into())).collect());
        assert_eq!(seq(&[3]).unwrap(), numbers(&[1, 2, 3]));
        assert_eq!(seq(&[0]).unwrap(), numbers(&[]));
        assert_eq!(seq(&[2, 4]).unwrap(), numbers(&[2, 3, 4]));
        assert_eq!(seq(&[0, 7, 3]).unwrap(), numbers(&[0, 3, 6]));
        assert_eq!(seq(&[5, 1, -2]).unwrap(), numbers(&[5, 3, 1]));
        assert_eq!(seq(&[5, 1]).unwrap(), numbers(&[]));
        assert!(seq(&[1, 5, 0]).unwrap_err().to_string().contains("step cannot be 0"));
    }

    #[test]
    fn eval_uniq() {
        let scope = Scope::new();
        let expr = Expr::Pipe(
            Box::new(Expr::List(vec![
                Expr::Str(vec![StringPart::Literal("a".into())]),
                Expr::Str(vec![StringPart::Literal("b".into())]),
                Expr::Str(vec![StringPart::Literal("a".into())]),
            ])),
            vec!["uniq".into()],
            vec![],
        );
        assert_eq!(
            eval(&expr, &scope).unwrap(),
            Value::list(vec![Value::Str("a".into()), Value::Str("b".into()),])
        );
    }

    #[test]
    fn eval_pipe_chain() {
        let scope = Scope::new();
        // "  hello  " | trim | lines (single line, so just ["hello"])
        let expr = Expr::Pipe(
            Box::new(Expr::Pipe(
                Box::new(Expr::Str(vec![StringPart::Literal("  hello  ".into())])),
                vec!["trim".into()],
                vec![],
            )),
            vec!["lines".into()],
            vec![],
        );
        assert_eq!(
            eval(&expr, &scope).unwrap(),
            Value::list(vec![Value::Str("hello".into())])
        );
    }

    #[test]
    fn eval_env_with_default() {
        let scope = Scope::new();
        let expr = Expr::Call(
            vec!["env".into()],
            vec![
                Expr::Str(vec![StringPart::Literal("BIT_TEST_NONEXISTENT_VAR_12345".into())]),
                Expr::Str(vec![StringPart::Literal("fallback".into())]),
            ],
        );
        assert_eq!(eval(&expr, &scope).unwrap(), Value::Str("fallback".into()));
    }

    #[test]
    fn shell_join_quotes_strings_and_joins_lists() {
        let join = |value| call_builtin("shell_join", &[value]).unwrap();
        assert_eq!(join(Value::Str("plain".into())), Value::Str("plain".into()));
        assert_eq!(
            join(Value::Str("it's here".into())),
            Value::Str(r#""it's here""#.into())
        );
        assert_eq!(join(Value::Str("$HOME".into())), Value::Str("'$HOME'".into()));
        assert_eq!(join(Value::Str(String::new())), Value::Str("''".into()));
        assert_eq!(
            join(Value::list(vec![Value::Str("echo".into()), Value::Str("a b".into())])),
            Value::Str("echo 'a b'".into())
        );
    }

    #[test]
    fn shell_join_rejects_nul() {
        let err = call_builtin("shell_join", &[Value::Str("a\0b".into())]).unwrap_err();
        assert!(matches!(err, EvalError::Shell(_)), "{err}");
    }

    #[test]
    fn shell_split_splits_words() {
        assert_eq!(
            call_builtin("shell_split", &[Value::Str(r#"echo 'a b' "c\"d" e\ f"#.into())]).unwrap(),
            Value::list(vec![
                Value::Str("echo".into()),
                Value::Str("a b".into()),
                Value::Str("c\"d".into()),
                Value::Str("e f".into()),
            ])
        );
        let err = call_builtin("shell_split", &[Value::Str("'open".into())]).unwrap_err();
        assert!(matches!(err, EvalError::Shell(_)), "{err}");
    }

    #[test]
    fn shell_split_inverts_shell_join() {
        let words = Value::list(vec![
            Value::Str("it's".into()),
            Value::Str(String::new()),
            Value::Str("$HOME *".into()),
        ]);
        let joined = call_builtin("shell_join", std::slice::from_ref(&words)).unwrap();
        assert_eq!(call_builtin("shell_split", &[joined]).unwrap(), words);
    }

    #[test]
    fn project_dir_returns_working_directory() {
        let expected = std::env::current_dir().unwrap().to_string_lossy().into_owned();
        let expression = Expr::Call(vec!["project_dir".into()], vec![]);
        assert_eq!(eval(&expression, &Scope::new()).unwrap(), Value::Str(expected));
    }

    #[test]
    fn builtin_dynamic_values_roundtrip() {
        let missing = Value::Str("BIT_TEST_NONEXISTENT_VAR_12345".into());
        assert_eq!(
            call_builtin("env", &[missing.clone(), Value::Number(42.into())]).unwrap(),
            Value::Number(42.into())
        );
        assert_eq!(call_builtin("env", &[missing, Value::Null]).unwrap(), Value::Null);
        let precise = Value::Number("12345678901234567890.123456789".parse().unwrap());
        assert_eq!(
            call_builtin(
                "env",
                &[Value::Str("BIT_TEST_NONEXISTENT_VAR_12345".into()), precise.clone()]
            )
            .unwrap(),
            precise
        );
        let reference = Value::TargetRef("build[core]".into());
        assert_eq!(
            call_builtin(
                "env",
                &[Value::Str("BIT_TEST_NONEXISTENT_VAR_12345".into()), reference.clone()]
            )
            .unwrap(),
            reference.clone()
        );
        assert_eq!(
            call_builtin(
                "uniq",
                &[Value::list(vec![
                    Value::Number(1.into()),
                    Value::Number(1.into()),
                    Value::Number(2.into())
                ])]
            )
            .unwrap(),
            Value::list(vec![Value::Number(1.into()), Value::Number(2.into())])
        );
        assert_eq!(
            call_builtin(
                "uniq",
                &[Value::List(Type::TargetRef, vec![reference.clone(), reference.clone()])]
            )
            .unwrap(),
            Value::List(Type::TargetRef, vec![reference])
        );
    }

    #[test]
    fn eval_exec_pipe_trim() {
        let scope = Scope::new();
        let expr = Expr::Pipe(
            Box::new(Expr::Call(
                vec!["exec".into()],
                vec![Expr::Str(vec![StringPart::Literal("echo hello".into())])],
            )),
            vec!["trim".into()],
            vec![],
        );
        assert_eq!(eval(&expr, &scope).unwrap(), Value::Str("hello".into()));
    }

    #[test]
    fn eval_basename_string() {
        let scope = Scope::new();
        let expr = Expr::Pipe(
            Box::new(Expr::Str(vec![StringPart::Literal("/usr/bin/test".into())])),
            vec!["basename".into()],
            vec![],
        );
        assert_eq!(eval(&expr, &scope).unwrap(), Value::Str("test".into()));
    }

    #[test]
    fn eval_basename_list() {
        let scope = Scope::new();
        let expr = Expr::Pipe(
            Box::new(Expr::List(vec![
                Expr::Str(vec![StringPart::Literal("/a/b.txt".into())]),
                Expr::Str(vec![StringPart::Literal("/c/d.go".into())]),
            ])),
            vec!["basename".into()],
            vec![],
        );
        assert_eq!(
            eval(&expr, &scope).unwrap(),
            Value::list(vec![Value::Str("b.txt".into()), Value::Str("d.go".into()),])
        );
    }

    #[test]
    fn eval_dirname_string() {
        let scope = Scope::new();
        let expr = Expr::Pipe(
            Box::new(Expr::Str(vec![StringPart::Literal("/usr/bin/test".into())])),
            vec!["dirname".into()],
            vec![],
        );
        assert_eq!(eval(&expr, &scope).unwrap(), Value::Str("/usr/bin".into()));
    }

    #[test]
    fn eval_dirname_list() {
        let scope = Scope::new();
        let expr = Expr::Pipe(
            Box::new(Expr::List(vec![
                Expr::Str(vec![StringPart::Literal("/a/b.txt".into())]),
                Expr::Str(vec![StringPart::Literal("/c/d.go".into())]),
            ])),
            vec!["dirname".into()],
            vec![],
        );
        assert_eq!(
            eval(&expr, &scope).unwrap(),
            Value::list(vec![Value::Str("/a".into()), Value::Str("/c".into()),])
        );
    }

    #[test]
    fn eval_prefix_string() {
        let scope = Scope::new();
        let expr = Expr::Pipe(
            Box::new(Expr::Str(vec![StringPart::Literal("amd64".into())])),
            vec!["prefix".into()],
            vec![Expr::Str(vec![StringPart::Literal("linux/".into())])],
        );
        assert_eq!(eval(&expr, &scope).unwrap(), Value::Str("linux/amd64".into()));
    }

    #[test]
    fn eval_prefix_list() {
        let scope = Scope::new();
        let expr = Expr::Pipe(
            Box::new(Expr::List(vec![
                Expr::Str(vec![StringPart::Literal("amd64".into())]),
                Expr::Str(vec![StringPart::Literal("arm64".into())]),
            ])),
            vec!["prefix".into()],
            vec![Expr::Str(vec![StringPart::Literal("linux/".into())])],
        );
        assert_eq!(
            eval(&expr, &scope).unwrap(),
            Value::list(vec![Value::Str("linux/amd64".into()), Value::Str("linux/arm64".into()),])
        );
    }

    #[test]
    fn eval_suffix_string() {
        let scope = Scope::new();
        let expr = Expr::Pipe(
            Box::new(Expr::Str(vec![StringPart::Literal("app".into())])),
            vec!["suffix".into()],
            vec![Expr::Str(vec![StringPart::Literal(".exe".into())])],
        );
        assert_eq!(eval(&expr, &scope).unwrap(), Value::Str("app.exe".into()));
    }

    #[test]
    fn eval_suffix_list() {
        let scope = Scope::new();
        let expr = Expr::Pipe(
            Box::new(Expr::List(vec![
                Expr::Str(vec![StringPart::Literal("app".into())]),
                Expr::Str(vec![StringPart::Literal("lib".into())]),
            ])),
            vec!["suffix".into()],
            vec![Expr::Str(vec![StringPart::Literal(".so".into())])],
        );
        assert_eq!(
            eval(&expr, &scope).unwrap(),
            Value::list(vec![Value::Str("app.so".into()), Value::Str("lib.so".into()),])
        );
    }

    #[test]
    fn eval_trim_prefix_string() {
        let scope = Scope::new();
        let expr = Expr::Pipe(
            Box::new(Expr::Str(vec![StringPart::Literal("linux/amd64".into())])),
            vec!["trim_prefix".into()],
            vec![Expr::Str(vec![StringPart::Literal("linux/".into())])],
        );
        assert_eq!(eval(&expr, &scope).unwrap(), Value::Str("amd64".into()));
    }

    #[test]
    fn eval_trim_prefix_list_leaves_unmatched() {
        let scope = Scope::new();
        let expr = Expr::Pipe(
            Box::new(Expr::List(vec![
                Expr::Str(vec![StringPart::Literal("linux/amd64".into())]),
                Expr::Str(vec![StringPart::Literal("darwin/arm64".into())]),
            ])),
            vec!["trim_prefix".into()],
            vec![Expr::Str(vec![StringPart::Literal("linux/".into())])],
        );
        assert_eq!(
            eval(&expr, &scope).unwrap(),
            Value::list(vec![Value::Str("amd64".into()), Value::Str("darwin/arm64".into()),])
        );
    }

    #[test]
    fn eval_trim_suffix_string() {
        let scope = Scope::new();
        let expr = Expr::Pipe(
            Box::new(Expr::Str(vec![StringPart::Literal("app.exe".into())])),
            vec!["trim_suffix".into()],
            vec![Expr::Str(vec![StringPart::Literal(".exe".into())])],
        );
        assert_eq!(eval(&expr, &scope).unwrap(), Value::Str("app".into()));
    }

    #[test]
    fn eval_trim_suffix_list_leaves_unmatched() {
        let scope = Scope::new();
        let expr = Expr::Pipe(
            Box::new(Expr::List(vec![
                Expr::Str(vec![StringPart::Literal("app.so".into())]),
                Expr::Str(vec![StringPart::Literal("lib.a".into())]),
            ])),
            vec!["trim_suffix".into()],
            vec![Expr::Str(vec![StringPart::Literal(".so".into())])],
        );
        assert_eq!(
            eval(&expr, &scope).unwrap(),
            Value::list(vec![Value::Str("app".into()), Value::Str("lib.a".into()),])
        );
    }

    #[test]
    fn eval_sha256() {
        let scope = Scope::new();
        let expr = Expr::Pipe(
            Box::new(Expr::Str(vec![StringPart::Literal("hello".into())])),
            vec!["sha256".into()],
            vec![],
        );
        assert_eq!(
            eval(&expr, &scope).unwrap(),
            Value::Str("2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824".into())
        );
    }

    #[test]
    fn eval_filter() {
        let scope = Scope::new();
        let expr = Expr::Pipe(
            Box::new(Expr::List(vec![
                Expr::Str(vec![StringPart::Literal("main.go".into())]),
                Expr::Str(vec![StringPart::Literal("main_test.go".into())]),
                Expr::Str(vec![StringPart::Literal("util.go".into())]),
            ])),
            vec!["filter".into()],
            vec![Expr::Str(vec![StringPart::Literal("_test\\.go$".into())])],
        );
        assert_eq!(
            eval(&expr, &scope).unwrap(),
            Value::list(vec![Value::Str("main_test.go".into())])
        );
    }

    #[test]
    fn eval_filter_invalid_pattern() {
        let scope = Scope::new();
        let expr = Expr::Pipe(
            Box::new(Expr::List(vec![Expr::Str(vec![StringPart::Literal("a".into())])])),
            vec!["filter".into()],
            vec![Expr::Str(vec![StringPart::Literal("(".into())])],
        );
        assert!(matches!(eval(&expr, &scope), Err(EvalError::Regex(_))));
    }

    #[test]
    fn eval_replace_string_with_captures() {
        let scope = Scope::new();
        let expr = Expr::Pipe(
            Box::new(Expr::Str(vec![StringPart::Literal("v1.2.3-v4.5.6".into())])),
            vec!["replace".into()],
            vec![
                Expr::Str(vec![StringPart::Literal("v(\\d+)\\.(\\d+)\\.\\d+".into())]),
                Expr::Str(vec![StringPart::Literal("$1.$2".into())]),
            ],
        );
        assert_eq!(eval(&expr, &scope).unwrap(), Value::Str("1.2-4.5".into()));
    }

    #[test]
    fn eval_replace_list() {
        let scope = Scope::new();
        let expr = Expr::Pipe(
            Box::new(Expr::List(vec![
                Expr::Str(vec![StringPart::Literal("cmd/api/main.go".into())]),
                Expr::Str(vec![StringPart::Literal("README.md".into())]),
            ])),
            vec!["replace".into()],
            vec![
                Expr::Str(vec![StringPart::Literal("^cmd/([^/]+)/.*$".into())]),
                Expr::Str(vec![StringPart::Literal("${1}".into())]),
            ],
        );
        assert_eq!(
            eval(&expr, &scope).unwrap(),
            Value::list(vec![Value::Str("api".into()), Value::Str("README.md".into())])
        );
    }
}
