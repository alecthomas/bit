use std::fs;
use std::process;
use std::sync::Arc;

use clap::{CommandFactory, FromArgMatches, Parser};
use yansi::Paint;

use bit::cache::{BuildCache, Location};
use bit::engine;
use bit::file_tracker::FileTracker;
use bit::loader;
use bit::output::Output;
use bit::provider::{FuncSignature, ProviderRegistry, ResourceSchema};
use bit::providers::docker::DockerProvider;
use bit::providers::exec::ExecProvider;
use bit::providers::go::GoProvider;
use bit::providers::java::JavaProvider;
use bit::providers::pnpm::PnpmProvider;
use bit::providers::protobuf::buf::BufProvider;
use bit::providers::protobuf::protoc::ProtocProvider;
use bit::providers::rust::RustProvider;
use bit::state;
use bit::value::Map;
use bit::value::StructField;

#[derive(Parser)]
#[command(
    name = "bit",
    about = "bit — Build It",
    long_about = r##"Bit is a declarative build tool. It reads BUILD.bit, tracks dependencies and state, and runs only the targets that need work.

BUILD.bit example (illustrative):
  import "./modules/app" as app               # Load a local module.
  import "github.com/acme/build" as tools     # Load a Git module under this alias.

  param version: string = "dev"               # Set with -P version=v1; defaults are optional.
  # Types: string, number (or int), bool, duration, path, [type], {string = type}, type | type.

  let arch = ["amd64", "arm64"]               # Bind a list for matrix expansion.
  let label = "app-#{version}"                # Double quotes interpolate expressions.
  let literal = 'app-#{version}'              # Single quotes keep text literal.

  # Conditionals use if/then/else; comparisons support == and !=.
  let mode = if version == "dev" then "debug" else "release"

  # Map values may differ; annotate a key to check its value's type.
  let options = { name: string = "Bob", retries = 2, age: int = null }
  let timeout = 5s
  let enabled = true
  let absent = null
  let names = ["api"] + ["web"]               # + adds numbers, strings, or lists.

  # Calls and pipes can compute values during configuration.
  let revision = exec("git rev-parse --short HEAD") | trim

  # <<-EOL strips common indentation; <<EOL preserves it.
  let script = <<-EOL
    echo #{label}
  EOL

  # pre targets run before default-phase targets.
  pre prepare = exec { command = "mkdir -p dist" }

  binary[arch] = go.exe {                     # One target per arch; provider.resource form.
    package = "./cmd/app"
    goarch = arch
    depends_on = [prepare]                    # Content dependency; target.output also adds one.
    concurrency = 1                           # Limit concurrent slices of this matrix target.
  }

  # protected must be named directly to clean; explicit excludes it from bit ...
  # large marks a long-running or resource-heavy target.
  protected explicit large publish(name: string, profile = "release") = exec {
    command = "echo #{name} #{profile}"       # Interpolate target parameters.
    after = [binary]                          # Ordering only, without change propagation.
  }

  post report = exec { command = script }     # Run after default-phase targets.

  group default = [binary]                    # Run with bit; bit <name> runs another group.
  # Group arguments are named on the command line: bit deploy name=app.
  group deploy(name: string) = [publish(name = name)]

  output artifact = binary["amd64"].path      # Export a value from a module.

Use --schema to list all available resources and functions.
Use --docs to read the full documentation, or --docs <TOPIC> for one section."##,
    version = env!("CARGO_PKG_VERSION")
)]
struct Cli {
    /// Number of parallel jobs (default: number of CPUs)
    #[arg(short = 'j', long = "jobs")]
    jobs: Option<usize>,

    /// Set a parameter value (e.g. -P verbose=true)
    #[arg(short = 'P', long = "param", value_name = "KEY=VALUE")]
    params: Vec<String>,

    /// Limit targets to those affected since merge-base(REF, HEAD); REF defaults
    /// to origin/HEAD, and a REF that is not a commit is read as a target
    #[arg(long, value_name = "REF", num_args = 0..=1, default_missing_value = DEFAULT_SINCE)]
    since: Option<String>,

    /// Show what would change without applying
    #[arg(short = 'p', long)]
    plan: bool,

    /// Destroy named targets and their dependents; protected targets must be named directly
    #[arg(short = 'c', long)]
    clean: bool,

    /// Build cache to use: disk:// (default), disk://PATH, s3://BUCKET/PREFIX
    /// (read-only), or s3+rw://BUCKET/PREFIX. Defaults to $BIT_CACHE. With
    /// --clean, delete everything in it instead (disk only). See `bit --docs
    /// shared-build-cache`
    #[arg(long, value_name = "URI")]
    cache: Option<String>,

    /// Force builds past change detection and cache; with --clean, continue past errors
    #[arg(short = 'f', long)]
    force: bool,

    /// Dump evaluated inputs and stored outputs
    #[arg(short = 'd', long)]
    dump: bool,

    /// Show parameters, groups, and outputs
    #[arg(short = 'i', long)]
    info: bool,

    /// List groups; repeat (-ll) to list all targets
    #[arg(short = 'l', long, action = clap::ArgAction::Count)]
    list: u8,

    /// Render the target dependency graph as ASCII art
    #[arg(short = 'g', long)]
    graph: bool,

    /// Show built-in functions and provider schemas (optional filter: "env", "go.packages")
    #[arg(short = 's', long, num_args = 0..=1, default_missing_value = "")]
    schema: Option<String>,

    /// Re-resolve git imports against their requested refs and rewrite
    /// `BUILD.bit.lock`. Positional arguments, if any, filter which repos
    /// to update (match by `host/owner/repo` or by full import URL).
    #[arg(short = 'u', long)]
    update: bool,

    /// Format BUILD.bit, or a specified .bit file, in place
    #[arg(long)]
    fmt: bool,

    /// Render a CI configuration that runs the selection, with large targets in
    /// separate jobs, from a built-in template ("github") or a template file
    /// path containing "/". See `bit --docs ci`
    #[arg(long, value_name = "TEMPLATE")]
    ci: Option<String>,

    /// Print bit's documentation, or only the section on TOPIC (e.g. "ci",
    /// "targets"); styled on a terminal, plain Markdown otherwise
    #[arg(long, value_name = "TOPIC", num_args = 0..=1, default_missing_value = "")]
    docs: Option<String>,

    /// Output in JSON format (applies to --schema and --graph)
    #[arg(long)]
    json: bool,

    /// Emit verbose debug information through the output system
    #[arg(short = 'D', long)]
    debug: bool,

    /// Suppress all output except errors and the output of failing targets
    #[arg(short = 'q', long)]
    quiet: bool,

    /// Disable live scrolling regions; stream all output line-by-line.
    #[arg(short = 'L', long)]
    long: bool,

    /// Groups or targets to operate on, followed by name=value arguments
    targets: Vec<String>,
}

fn default_registry(tracker: &Arc<FileTracker>) -> ProviderRegistry {
    let mut reg = ProviderRegistry::new();
    reg.register(Box::new(ExecProvider::new(tracker.clone())));
    reg.register(Box::new(DockerProvider::new(tracker.clone())));
    reg.register(Box::new(BufProvider::new(tracker.clone())));
    reg.register(Box::new(ProtocProvider::new(tracker.clone())));
    reg.register(Box::new(GoProvider::new(tracker.clone())));
    reg.register(Box::new(JavaProvider::new(tracker.clone())));
    reg.register(Box::new(PnpmProvider::new(tracker.clone())));
    reg.register(Box::new(RustProvider::new(tracker.clone())));
    reg
}

/// Parse "key=value" strings into a typed Value Map.
///
/// Values are inferred as bool, int, or string.
fn parse_params(raw: &[String]) -> Map {
    let mut params = Map::new();
    for item in raw {
        let Some((key, val)) = item.split_once('=') else {
            eprintln!("{} invalid param (expected key=value): {item}", error_label());
            process::exit(1);
        };
        let value = if val == "true" {
            bit::value::Value::Bool(true)
        } else if val == "false" {
            bit::value::Value::Bool(false)
        } else if let Ok(n) = val.parse::<bigdecimal::BigDecimal>() {
            bit::value::Value::Number(n)
        } else {
            bit::value::Value::Str(val.to_owned())
        };
        params.insert(key.to_owned(), value);
    }
    params
}

const DEFAULT_SINCE: &str = "origin/HEAD";

/// Clap reads `bit --since build` as ref `build`; a non-commit value is
/// returned to its place among the targets and the default ref is used.
fn reclaim_since_target(cli: &mut Cli, matches: &clap::ArgMatches) {
    let Some(since) = cli
        .since
        .take_if(|since| since != DEFAULT_SINCE && !bit::git::is_commit(std::path::Path::new("."), since))
    else {
        return;
    };
    let since_index = matches.index_of("since").expect("--since has a value");
    let position = matches
        .indices_of("targets")
        .map_or(0, |indices| indices.filter(|&index| index < since_index).count());
    cli.targets.insert(position, since);
    cli.since = Some(DEFAULT_SINCE.to_owned());
}

fn parse_invocations(raw: &[String]) -> Result<Vec<bit::invocation::Invocation>, String> {
    let mut invocations: Vec<bit::invocation::Invocation> = Vec::new();
    for item in raw {
        if let Some((name, value)) = item.split_once('=') {
            let Some(invocation) = invocations.last_mut() else {
                return Err(format!("argument '{item}' must follow a group or target name"));
            };
            let mut chars = name.chars();
            let valid = chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
            if !valid {
                return Err(format!("invalid argument '{item}' (expected name=value)"));
            }
            invocation.args.push((name.to_owned(), value.to_owned()));
        } else {
            invocations.push(bit::invocation::Invocation {
                name: item.clone(),
                args: Vec::new(),
            });
        }
    }
    Ok(invocations)
}

/// Search for BUILD.bit in the current directory and parent directories.
/// Changes to that directory so all relative paths resolve correctly.
/// Exits with an error if not found.
///
/// Invariant: bit never changes its working directory again, because
/// `project_dir()` reads it. Pass other directories to child processes.
fn find_and_chdir_project_root() {
    let mut dir = std::env::current_dir().unwrap_or_else(|e| {
        eprintln!("{} cannot determine current directory: {e}", error_label());
        process::exit(1);
    });
    loop {
        if dir.join("BUILD.bit").is_file() {
            std::env::set_current_dir(&dir).unwrap_or_else(|e| {
                eprintln!("{} cannot chdir to {}: {e}", error_label(), dir.display());
                process::exit(1);
            });
            return;
        }
        if !dir.pop() {
            break;
        }
    }
    eprintln!(
        "{} cannot find BUILD.bit in current or parent directories",
        error_label()
    );
    process::exit(1);
}

/// Parse `BUILD.bit` from the current directory or exit.
fn parse_build_bit() -> bit::ast::Module {
    let source = match fs::read_to_string("BUILD.bit") {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{} cannot read BUILD.bit: {e}", error_label());
            process::exit(1);
        }
    };
    match bit::parser::parse(&source, "BUILD.bit") {
        Ok(m) => m,
        Err(e) => {
            eprintln!("{} {e}", error_label());
            process::exit(1);
        }
    }
}

/// Resolve all `import` statements (honouring `BUILD.bit.lock` unless in
/// update mode) or exit. Returns the resolved roots and any lock changes.
fn resolve_imports_or_exit(module: &bit::ast::Module, mode: bit::import::UpdateMode) -> bit::import::ImportResolution {
    let cache_root = match bit::import::default_cache_root() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{} {e}", error_label());
            process::exit(1);
        }
    };
    match bit::import::resolve_imports(module, std::path::Path::new("."), &cache_root, mode) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{} {e}", error_label());
            process::exit(1);
        }
    }
}

fn load_module(
    registry: &ProviderRegistry,
    params: &Map,
    invocations: &[bit::invocation::Invocation],
) -> (
    bit::ast::Module,
    bit::dag::Dag,
    loader::BaseScope,
    Box<dyn bit::state::StateStore>,
    Vec<String>,
) {
    let root = std::path::Path::new(".");
    let store = match state::default_store(root) {
        Ok(s) => Box::new(s),
        Err(e) => {
            eprintln!("{} cannot open state store: {e}", error_label());
            process::exit(1);
        }
    };
    let module = parse_build_bit();
    let imports = resolve_imports_or_exit(&module, bit::import::UpdateMode::None);
    let (dag, base, selectors) =
        match loader::load_selected(&module, params, registry, store.as_ref(), &imports.roots, invocations) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("{} {e}", error_label());
                process::exit(1);
            }
        };
    (module, dag, base, store, selectors)
}

/// Variable naming the build cache when `--cache` does not.
const CACHE_ENV: &str = "BIT_CACHE";

/// The build cache `--cache` or `BIT_CACHE` names, or the default disk cache.
fn cache_location(cli: &Cli) -> Location {
    let uri = cli
        .cache
        .clone()
        .or_else(|| std::env::var(CACHE_ENV).ok().filter(|v| !v.is_empty()));
    match uri.map(|uri| uri.parse::<Location>()).transpose() {
        Ok(location) => location.unwrap_or_default(),
        Err(e) => {
            eprintln!("{} {e}", error_label());
            process::exit(1);
        }
    }
}

/// `bit --cache <uri> --clean`: delete everything in that cache, if its
/// backend allows it.
fn clean_cache(location: &Location) {
    let cleaned = bit::cache::backend(location).and_then(|backend| Ok(backend.clean()?));
    if let Err(e) = cleaned {
        eprintln!("{} cannot clean {location}: {e}", error_label());
        process::exit(1);
    }
}

/// Open the build cache for the project in the current directory. A cache
/// that cannot be opened only disables sharing; builds still run. A remote
/// that turns out to be unreachable is reported when it is first used.
fn open_build_cache(location: &Location, quiet: bool) -> BuildCache {
    let root = std::path::Path::new(".");
    match BuildCache::open(root, location) {
        Ok(cache) => cache,
        Err(e) => {
            if !quiet {
                eprintln!("{} build cache {location} unavailable: {e}", warning_label());
            }
            BuildCache::local_only(root)
        }
    }
}

/// Truncate a SHA for display while staying unambiguous within a project.
fn short_sha(sha: &str) -> &str {
    &sha[..sha.len().min(12)]
}

/// Create an Output formatter sized to the targets that will actually run.
fn make_output(dag: &bit::dag::Dag, targets: &[String], debug: bool, long: bool, quiet: bool) -> Output {
    let names = engine::resolve_order(dag, targets).unwrap_or_default();
    output_for_names(&names, debug, long, quiet)
}

fn output_for_names(names: &[String], debug: bool, long: bool, quiet: bool) -> Output {
    let name_refs: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
    Output::new(&name_refs)
        .with_debug(debug)
        .with_long(long)
        .with_quiet(quiet)
        .redraw_on_resize()
}

/// Compute per-node graph styles that reflect each target's planned action.
/// Invokes `engine::plan` with a silent Output so the event stream doesn't
/// pollute stdout before the graph is rendered. Plan errors are returned
/// to the caller so `--plan --graph` surfaces them instead of silently
/// degrading to an unstyled graph.
fn plan_styles(
    dag: &mut bit::dag::Dag,
    base: &bit::loader::BaseScope,
    cache: &BuildCache,
    order: &[String],
    tracker: &Arc<FileTracker>,
) -> Result<std::collections::HashMap<String, bit::graph::NodeStyle>, engine::EngineError> {
    use yansi::Paint;
    let silent = Output::silent();
    let plans = engine::plan_selected(dag, base, cache, &silent, order, tracker)?;
    Ok(plans
        .into_iter()
        .map(|bp| {
            let event = engine::plan_action_to_event(&bp.plan.action);
            let label = bp.name.clone();
            let dim = matches!(event, bit::output::Event::NoChange | bit::output::Event::Protected);
            let paint_with = |text: &str| {
                let painted = text.paint(event.color());
                if dim {
                    painted.dim().to_string()
                } else {
                    painted.to_string()
                }
            };
            let rendered = paint_with(&label);
            // Event::symbol() returns a single-char marker (`+`, `~`, `-`, `·`, `⊘`).
            let symbol = event.symbol();
            let arrow = symbol.chars().next().map(|glyph| (glyph, paint_with(symbol)));
            (bp.name, bit::graph::NodeStyle { label, rendered, arrow })
        })
        .collect())
}

/// Read the template `--ci` names: a file when the name contains `/`,
/// otherwise a built-in template.
fn ci_template(name: &str) -> Result<String, String> {
    if name.contains('/') {
        return fs::read_to_string(name).map_err(|e| format!("cannot read CI template {name}: {e}"));
    }
    bit::ci::builtin_template(name).map(str::to_owned).ok_or_else(|| {
        let builtins: Vec<_> = bit::ci::builtin_template_names().collect();
        format!(
            "unknown CI template '{name}' (built-in: {}; give a path containing '/' for a file)",
            builtins.join(", ")
        )
    })
}

/// `bit --docs [topic]`: styled for a terminal, plain Markdown for pipes or
/// `NO_COLOR`.
fn print_docs(topic: &str) {
    use std::io::Write;
    let docs = bit::docs::Docs::new(bit::docs::README);
    let markdown = match docs.select((!topic.is_empty()).then_some(topic)) {
        Ok(markdown) => markdown,
        Err(e) => {
            eprintln!("{} {e}", error_label());
            process::exit(1);
        }
    };
    let stdout = std::io::stdout();
    let text = if bit::output::colors_enabled(&stdout) {
        let (_, columns) = console::Term::stdout().size();
        bit::docs::render(markdown, columns.into())
    } else {
        markdown.to_owned()
    };
    // A reader such as `head` may close the pipe early; that is not an error.
    let _ = stdout.lock().write_all(text.as_bytes());
}

#[derive(Clone, Copy)]
enum SelectionMode {
    Selected,
    AllTargets,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Apply,
    CleanCache,
    Ci,
    Clean,
    Docs,
    Dump,
    Fmt,
    Graph,
    Info,
    List,
    Plan,
    Schema,
    Update,
}

impl Cli {
    /// Select once so mode-specific validation and dispatch cannot diverge.
    fn selected(&self) -> Option<Operation> {
        // `--clean` cleans the cache only when `--cache` names one on the
        // command line; a cache set in the environment never turns a target
        // clean into deleting the cache.
        let cleans_cache = self.clean && self.cache.is_some();
        let requested: Vec<_> = [
            self.schema.is_some().then_some(Operation::Schema),
            self.info.then_some(Operation::Info),
            self.update.then_some(Operation::Update),
            cleans_cache.then_some(Operation::CleanCache),
            self.graph.then_some(Operation::Graph),
            self.plan.then_some(Operation::Plan),
            (self.clean && !cleans_cache).then_some(Operation::Clean),
            (self.list > 0).then_some(Operation::List),
            self.dump.then_some(Operation::Dump),
            self.fmt.then_some(Operation::Fmt),
            self.ci.is_some().then_some(Operation::Ci),
            self.docs.is_some().then_some(Operation::Docs),
        ]
        .into_iter()
        .flatten()
        .collect();

        match requested.as_slice() {
            [] => Some(Operation::Apply),
            [operation] => Some(*operation),
            [Operation::Graph, Operation::Plan] => Some(Operation::Graph),
            _ => None,
        }
    }
}

impl Operation {
    fn allows_force(self) -> bool {
        matches!(self, Self::Apply | Self::Clean)
    }

    fn allows_since(self) -> bool {
        matches!(self, Self::Apply | Self::Dump | Self::Graph | Self::List | Self::Plan)
    }
}

#[derive(Debug, thiserror::Error)]
enum SelectionError {
    #[error("{0}")]
    Engine(#[from] engine::EngineError),
    #[error("{0}")]
    Git(#[from] bit::git::ChangesError),
}

fn selected_order(
    dag: &bit::dag::Dag,
    base: &bit::loader::BaseScope,
    cache: &BuildCache,
    targets: &[String],
    since: Option<&str>,
    mode: SelectionMode,
    tracker: &Arc<FileTracker>,
) -> Result<Vec<String>, SelectionError> {
    let order = match mode {
        SelectionMode::Selected => engine::resolve_order(dag, targets)?,
        SelectionMode::AllTargets if targets.is_empty() => dag.topo_order().map_err(engine::EngineError::from)?,
        SelectionMode::AllTargets => engine::resolve_order(dag, targets)?,
    };
    let Some(since) = since else {
        return Ok(order);
    };
    let changes = bit::git::changes_since(std::path::Path::new("."), since)?;
    Ok(engine::affected_order(dag, base, cache, &order, &changes, tracker)?)
}

#[allow(clippy::too_many_arguments)]
fn selected_order_or_exit(
    dag: &bit::dag::Dag,
    base: &bit::loader::BaseScope,
    cache: &BuildCache,
    targets: &[String],
    since: Option<&str>,
    mode: SelectionMode,
    tracker: &Arc<FileTracker>,
    quiet: bool,
) -> Option<Vec<String>> {
    let order = match selected_order(dag, base, cache, targets, since, mode, tracker) {
        Ok(order) => order,
        Err(error) => {
            eprintln!("{} {error}", error_label());
            process::exit(1);
        }
    };
    if since.is_some() && order.is_empty() {
        if !quiet {
            println!("No affected targets.");
        }
        None
    } else {
        Some(order)
    }
}

/// Style a stderr diagnostic label. yansi's global switch follows stdout, so
/// stderr styling is decided separately and the codes are written directly.
fn stderr_label(text: &str, style: yansi::Style) -> String {
    if bit::output::colors_enabled(&std::io::stderr()) {
        format!("{}{text}{}", style.prefix(), style.suffix())
    } else {
        text.to_owned()
    }
}

fn error_label() -> String {
    stderr_label("error:", yansi::Style::new().red().bold())
}

fn warning_label() -> String {
    stderr_label("warning:", yansi::Style::new().yellow().bold())
}

fn main() {
    // Every styled stdout write goes through yansi, so one global switch
    // keeps pipes, TERM=dumb and NO_COLOR free of escape codes.
    if !bit::output::colors_enabled(&std::io::stdout()) {
        yansi::disable();
    }
    let matches = Cli::command().get_matches();
    let mut cli = Cli::from_arg_matches(&matches).unwrap_or_else(|error| error.exit());
    let Some(operation) = cli.selected() else {
        eprintln!(
            "{} operation modes are mutually exclusive (except --plan --graph)",
            error_label()
        );
        process::exit(1);
    };
    // The JSON graph is a pure adjacency map, so it has nowhere to put
    // planned actions.
    if cli.json && cli.graph && cli.plan {
        eprintln!("{} --json cannot be combined with --plan --graph", error_label());
        process::exit(1);
    }

    // Without a cache directory, executables are still fingerprinted, just
    // read on every run.
    //
    // Bump the version when `hash_file` changes, or cached tools keep old hashes.
    let tracker = match bit::cache::default_dir() {
        Ok(root) => FileTracker::with_executable_cache(root.join("executable-hashes-v2.json")),
        Err(_) => FileTracker::new(),
    };
    let tracker = Arc::new(tracker);

    if cli.force && !operation.allows_force() {
        eprintln!("{} --force can only be used for builds or with --clean", error_label());
        process::exit(1);
    }

    if cli.since.is_some() && !operation.allows_since() {
        eprintln!("{} --since is not supported for this operation", error_label());
        process::exit(1);
    }
    // Generated jobs run plain `bit`, so parameters would not reach them.
    if operation == Operation::Ci && !cli.params.is_empty() {
        eprintln!("{} --ci does not accept -P parameters", error_label());
        process::exit(1);
    }
    // A template path is relative to where bit runs, so read it before
    // moving to the project root.
    let ci_template = match cli.ci.as_deref().map(ci_template) {
        None => None,
        Some(Ok(source)) => Some(source),
        Some(Err(e)) => {
            eprintln!("{} {e}", error_label());
            process::exit(1);
        }
    };
    if cli.since.is_some() && cli.list == 1 {
        eprintln!("{} --since requires -ll when listing targets", error_label());
        process::exit(1);
    }

    if let Some(topic) = cli.docs.as_deref() {
        print_docs(topic);
        return;
    }

    if matches!(operation, Operation::Fmt) {
        if cli.targets.len() > 1 || cli.targets.first().is_some_and(|path| !path.ends_with(".bit")) {
            eprintln!("{} --fmt accepts zero or one .bit file path", error_label());
            process::exit(1);
        }
        let path = if let Some(path) = cli.targets.first() {
            std::path::Path::new(path)
        } else {
            find_and_chdir_project_root();
            std::path::Path::new("BUILD.bit")
        };
        if let Err(error) = format_bit_file(path) {
            eprintln!("{} {}: {error}", error_label(), path.display());
            process::exit(1);
        }
        return;
    }

    // --schema doesn't need the full DAG, but it does need imports resolved
    // so it can show schemas for imported modules.
    if matches!(operation, Operation::Schema) {
        let filter = cli.schema.as_deref().expect("schema operation has a filter");
        let registry = default_registry(&tracker);
        find_and_chdir_project_root();
        let module = parse_build_bit();
        let imports = resolve_imports_or_exit(&module, bit::import::UpdateMode::None);
        let filter = if filter.is_empty() { None } else { Some(filter) };
        if cli.json {
            print_schema_json(&registry, &imports.roots, filter, cli.quiet);
        } else {
            print_schema(&registry, &imports.roots, filter, cli.quiet);
        }
        return;
    }

    // --info doesn't need the full DAG
    if matches!(operation, Operation::Info) {
        find_and_chdir_project_root();
        print_info(cli.quiet);
        return;
    }

    // --update re-resolves git imports and rewrites BUILD.bit.lock.
    if matches!(operation, Operation::Update) {
        find_and_chdir_project_root();
        let module = parse_build_bit();
        let filter = if cli.targets.is_empty() {
            None
        } else {
            Some(cli.targets.clone())
        };
        let res = resolve_imports_or_exit(&module, bit::import::UpdateMode::Update(filter));
        if !cli.quiet {
            for f in &res.unmatched_filters {
                eprintln!("{} --update filter {f:?} matched no repos", warning_label());
            }
            if res.changes.is_empty() {
                println!("no changes");
            } else {
                for change in &res.changes {
                    let old = change.old.as_deref().map(short_sha).unwrap_or("—");
                    let new = short_sha(&change.new);
                    println!("{} {old} -> {new}", change.repo);
                }
            }
        }
        return;
    }

    // Cleaning a cache operates on the cache alone and needs no project.
    let location = cache_location(&cli);
    if matches!(operation, Operation::CleanCache) {
        if !cli.targets.is_empty() {
            eprintln!("{} --cache --clean does not accept targets", error_label());
            process::exit(1);
        }
        clean_cache(&location);
        return;
    }

    find_and_chdir_project_root();
    reclaim_since_target(&mut cli, &matches);
    let registry = default_registry(&tracker);
    let params = parse_params(&cli.params);
    let invocations = match parse_invocations(&cli.targets) {
        Ok(invocations) => invocations,
        Err(error) => {
            eprintln!("{} {error}", error_label());
            process::exit(1);
        }
    };
    let cache = open_build_cache(&location, cli.quiet);
    let jobs = cli
        .jobs
        .unwrap_or_else(|| std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1));
    if matches!(operation, Operation::Ci) {
        let (_module, dag, _base, _store, targets) = load_module(&registry, &params, &invocations);
        let jobs = engine::resolve_order(&dag, &targets)
            .map_err(|e| e.to_string())
            .and_then(|order| bit::ci::partition(&dag, &order).map_err(|e| e.to_string()));
        let jobs = match jobs {
            Ok(jobs) => jobs,
            Err(e) => {
                eprintln!("{} {e}", error_label());
                process::exit(1);
            }
        };
        let project = std::path::Path::new(".");
        let Some(prefix) = bit::git::prefix(project) else {
            eprintln!("{} --ci requires a Git repository", error_label());
            process::exit(1);
        };
        let default_branch = bit::git::default_branch(project);
        let working_directory = prefix.trim_end_matches('/');
        let name = cli.ci.as_deref().expect("--ci names a template");
        let mut command = vec!["bit".to_owned(), "--ci".to_owned(), name.to_owned()];
        command.extend(cli.targets.iter().cloned());
        let rendered = bit::ci::render(
            name,
            ci_template.as_deref().expect("--ci template was read"),
            &jobs,
            &bit::ci::TemplateContext {
                command: &command,
                working_directory: (!working_directory.is_empty()).then_some(working_directory),
                default_branch: default_branch.as_deref(),
            },
        );
        match rendered {
            Ok(rendered) if !cli.quiet => print!("{rendered}"),
            Ok(_) => {}
            Err(e) => {
                eprintln!("{} {e}", error_label());
                process::exit(1);
            }
        }
    } else if matches!(operation, Operation::Graph) {
        let (_module, mut dag, base, _store, targets) = load_module(&registry, &params, &invocations);
        let Some(names) = selected_order_or_exit(
            &dag,
            &base,
            &cache,
            &targets,
            cli.since.as_deref(),
            SelectionMode::Selected,
            &tracker,
            cli.quiet,
        ) else {
            return;
        };
        let styles = if cli.plan {
            match plan_styles(&mut dag, &base, &cache, &names, &tracker) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("{} {e}", error_label());
                    process::exit(1);
                }
            }
        } else {
            std::collections::HashMap::new()
        };
        if !cli.quiet {
            if cli.json {
                println!("{}", bit::graph::render_json(&dag, &names));
            } else {
                println!("{}", bit::graph::render(&dag, &names, &styles));
            }
        }
    } else if matches!(operation, Operation::Plan) {
        let (_module, mut dag, base, _store, targets) = load_module(&registry, &params, &invocations);
        let Some(names) = selected_order_or_exit(
            &dag,
            &base,
            &cache,
            &targets,
            cli.since.as_deref(),
            SelectionMode::Selected,
            &tracker,
            cli.quiet,
        ) else {
            return;
        };
        let output = output_for_names(&names, cli.debug, cli.long, cli.quiet);
        if let Err(e) = engine::plan_selected(&mut dag, &base, &cache, &output, &names, &tracker) {
            eprintln!("{} {e}", error_label());
            process::exit(1);
        }
    } else if matches!(operation, Operation::Clean) {
        let (_module, mut dag, _base, store, targets) = load_module(&registry, &params, &invocations);
        let output = make_output(&dag, &targets, cli.debug, cli.long, cli.quiet);
        if let Err(e) = engine::destroy(&mut dag, store.as_ref(), &output, &targets, cli.force) {
            eprintln!("{} {e}", error_label());
            process::exit(1);
        }
    } else if matches!(operation, Operation::List) {
        let (module, dag, base, _store, targets) = load_module(&registry, &params, &invocations);
        if cli.since.is_some() {
            let Some(names) = selected_order_or_exit(
                &dag,
                &base,
                &cache,
                &targets,
                cli.since.as_deref(),
                SelectionMode::AllTargets,
                &tracker,
                cli.quiet,
            ) else {
                return;
            };
            if !cli.quiet {
                print_target_tree(&dag, &names);
            }
        } else if cli.list == 1 {
            if !cli.quiet {
                print_groups(&dag, &module);
            }
        } else {
            match dag.topo_order() {
                Ok(names) if !cli.quiet => print_target_tree(&dag, &names),
                Ok(_) => {}
                Err(e) => {
                    eprintln!("{} {e}", error_label());
                    process::exit(1);
                }
            }
        }
    } else if matches!(operation, Operation::Dump) {
        let (_module, mut dag, base, _store, targets) = load_module(&registry, &params, &invocations);
        let Some(names) = selected_order_or_exit(
            &dag,
            &base,
            &cache,
            &targets,
            cli.since.as_deref(),
            SelectionMode::Selected,
            &tracker,
            cli.quiet,
        ) else {
            return;
        };
        if let Err(e) = engine::dump_selected(&mut dag, &base, &names, cli.quiet) {
            eprintln!("{} {e}", error_label());
            process::exit(1);
        }
    } else {
        // Default: apply
        let (_module, mut dag, base, store, targets) = load_module(&registry, &params, &invocations);
        let Some(names) = selected_order_or_exit(
            &dag,
            &base,
            &cache,
            &targets,
            cli.since.as_deref(),
            SelectionMode::Selected,
            &tracker,
            cli.quiet,
        ) else {
            return;
        };
        let output = output_for_names(&names, cli.debug, cli.long, cli.quiet);
        let result = if cli.force {
            engine::apply_selected_forced(&mut dag, &base, store.as_ref(), &cache, &output, &names, jobs, &tracker)
        } else {
            engine::apply_selected(&mut dag, &base, store.as_ref(), &cache, &output, &names, jobs, &tracker)
        };
        if let Err(e) = result {
            eprintln!("{} {e}", error_label());
            process::exit(1);
        }
    }
    // Last, so the run's output is complete before any trim starts.
    cache.trim();
}

fn format_bit_file(path: &std::path::Path) -> anyhow::Result<()> {
    let source = fs::read_to_string(path)?;
    let formatted = bit::fmt::format(&source, &path.display().to_string())?;
    if formatted != source {
        fs::write(path, formatted)?;
    }
    Ok(())
}

fn print_groups(dag: &bit::dag::Dag, module: &bit::ast::Module) {
    let mut declarations: std::collections::HashMap<&str, &bit::ast::Group> = dag
        .group_declarations()
        .iter()
        .map(|(name, group)| (name.as_str(), group))
        .collect();
    declarations.extend(module.statements.iter().filter_map(|statement| match statement {
        bit::ast::Statement::Group(group) => Some((group.name.as_str(), group)),
        _ => None,
    }));
    let mut groups: Vec<_> = declarations.values().copied().collect();
    groups.sort_by(|left, right| left.name.cmp(&right.name));

    if groups.is_empty() {
        println!("No groups defined.");
        return;
    }

    for group in groups {
        let signature = format!("{}{}", group.name, format_formal_params(&group.params));
        match group.doc.as_deref() {
            Some(doc) => {
                let mut lines = doc.lines();
                let first = lines.next().unwrap_or("");
                let suffix = if lines.next().is_some() { "…" } else { "" };
                println!("{} — {}{}", signature.bold(), first.dim(), suffix.dim());
            }
            None => println!("{}", signature.bold()),
        }
    }
}

fn format_formal_params(params: &[bit::ast::Param]) -> String {
    if params.is_empty() {
        return String::new();
    }
    let values = params
        .iter()
        .map(|param| {
            let default = param
                .default
                .as_ref()
                .map(|value| format!(" = {value}"))
                .unwrap_or_default();
            format!("{} : {}{default}", param.name, param.typ)
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!("({values})")
}

/// Render the DAG as a tree with dependencies indented beneath the targets
/// that require them. Shared dependencies are grouped under their primary
/// dependent (content-coupled edge preferred over synthetic ordering edges,
/// ties broken alphabetically) and name the other dependents in an
/// `(also: x, y)` suffix.
fn print_target_tree(dag: &bit::dag::Dag, names: &[String]) {
    use std::collections::HashMap;

    let mut children: HashMap<Option<String>, Vec<String>> = HashMap::new();
    for name in names {
        let parent = dag.primary_dependent(name);
        children.entry(parent).or_default().push(name.clone());
    }
    for kids in children.values_mut() {
        kids.sort();
    }
    print_target_tree_node(dag, &children, None, 0);
}

fn print_target_tree_node(
    dag: &bit::dag::Dag,
    children: &std::collections::HashMap<Option<String>, Vec<String>>,
    parent: Option<&str>,
    depth: usize,
) {
    let key = parent.map(String::from);
    let Some(kids) = children.get(&key) else { return };
    for name in kids {
        let Some(node) = dag.get_node(name) else { continue };
        let pad = "  ".repeat(depth);
        let typ = format!("{}.{}", node.provider, node.resource_name);
        // Show extra content-coupled dependents inline. Phase-edge
        // ordering dependents are omitted — they apply to every default
        // target and would just be noise.
        let primary = dag.primary_dependent(name);
        let mut others: Vec<String> = dag
            .content_dependents(name)
            .into_iter()
            .filter(|dependent| Some(dependent.as_str()) != primary.as_deref())
            .collect();
        others.sort();
        let also = if others.is_empty() {
            String::new()
        } else {
            format!(" (also: {})", others.join(", "))
        };
        match &node.doc {
            Some(doc) => {
                // Terse listing: first line only, ellipsis if truncated.
                let mut lines = doc.lines();
                let first = lines.next().unwrap_or("");
                let suffix = if lines.next().is_some() { "…" } else { "" };
                println!("{pad}{name} ({}) — {}{}{also}", typ.dim(), first.dim(), suffix.dim());
            }
            None => println!("{pad}{name} ({}){also}", typ.dim()),
        }
        print_target_tree_node(dag, children, Some(name), depth + 1);
    }
}

fn print_info(quiet: bool) {
    use bit::ast::Statement;

    let source = match fs::read_to_string("BUILD.bit") {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{} cannot read BUILD.bit: {e}", error_label());
            process::exit(1);
        }
    };
    let module = match bit::parser::parse(&source, "BUILD.bit") {
        Ok(m) => m,
        Err(e) => {
            eprintln!("{} {e}", error_label());
            process::exit(1);
        }
    };

    if quiet {
        return;
    }

    let module_params: Vec<_> = module
        .statements
        .iter()
        .filter_map(|s| match s {
            Statement::Param(p) => Some(p),
            _ => None,
        })
        .collect();
    let groups: Vec<_> = module
        .statements
        .iter()
        .filter_map(|s| match s {
            Statement::Group(t) => Some(t),
            _ => None,
        })
        .collect();
    let outputs: Vec<_> = module
        .statements
        .iter()
        .filter_map(|s| match s {
            Statement::Output(o) => Some(o),
            _ => None,
        })
        .collect();

    if !module_params.is_empty() {
        println!("{}:", "Parameters".bold());
        for p in &module_params {
            let typ = p.typ.to_string();
            let default = p.default.as_ref().map(|d| format!(" = {d}")).unwrap_or_default();
            let sig = format!("{typ}{default}");
            match &p.doc {
                Some(doc) => println!("  {} ({}) — {}", p.name.bold(), sig.dim(), doc.dim()),
                None => println!("  {} ({})", p.name.bold(), sig.dim()),
            }
        }
        println!();
    }

    if !groups.is_empty() {
        println!("{}:", "Groups".bold());
        for t in &groups {
            let signature = format!("{}{}", t.name, format_formal_params(&t.params));
            match &t.doc {
                Some(doc) => println!("  {} — {}", signature.bold(), doc.dim()),
                None => println!("  {}", signature.bold()),
            }
        }
        println!();
    }

    if !outputs.is_empty() {
        println!("{}:", "Outputs".bold());
        for o in &outputs {
            match &o.doc {
                Some(doc) => println!("  {} — {}", o.name.bold(), doc.dim()),
                None => println!("  {}", o.name.bold()),
            }
        }
        println!();
    }

    if module_params.is_empty() && groups.is_empty() && outputs.is_empty() {
        println!("No parameters, groups, or outputs defined.");
    }
}

enum SchemaEntry {
    /// `shared` holds the fields every target accepts that the resource
    /// does not declare itself. Output marks them, after the resource's own.
    Resource {
        name: String,
        schema: ResourceSchema,
        shared: Vec<(String, StructField)>,
    },
    Function {
        name: String,
        signature: FuncSignature,
    },
    Builtin(FuncSignature),
}

/// Collect all matching built-ins, native providers, and imported module resources.
fn collect_schema_entries(
    registry: &ProviderRegistry,
    import_roots: &[bit::import::ImportRoot],
    filter: Option<&str>,
) -> Vec<SchemaEntry> {
    let module_schemas = scan_module_schemas(import_roots);

    let mut entries = Vec::new();

    let filter_parts = filter.map(|f| match f.split_once('.') {
        Some((p, r)) => (p, Some(r)),
        None => (f, None),
    });

    for builtin in bit::expr::builtin_functions() {
        if filter.is_none_or(|name| name == builtin.name) {
            entries.push(SchemaEntry::Builtin(builtin));
        }
    }

    for provider_name in registry.provider_names() {
        if let Some((fp, _)) = filter_parts
            && fp != provider_name
        {
            continue;
        }
        for res in registry.provider_resources(provider_name) {
            if let Some((_, Some(fr))) = filter_parts
                && fr != res.name()
            {
                continue;
            }
            let display = if res.name() == provider_name {
                provider_name.to_owned()
            } else {
                format!("{provider_name}.{}", res.name())
            };
            let schema = res.schema();
            entries.push(SchemaEntry::Resource {
                name: display,
                shared: shared_fields(&schema, |_| true),
                schema,
            });
        }
        for function in registry.provider_functions(provider_name) {
            if let Some((_, Some(member))) = filter_parts
                && member != function.name
            {
                continue;
            }
            entries.push(SchemaEntry::Function {
                name: format!("{provider_name}.{}", function.name),
                signature: function,
            });
        }
    }

    for (display_name, mod_resource, schema) in &module_schemas {
        let mod_provider = display_name.split('.').next().unwrap_or(display_name);
        if let Some((fp, _)) = filter_parts
            && fp != mod_provider
        {
            continue;
        }
        if let Some((_, Some(fr))) = filter_parts
            && fr != mod_resource.as_str()
        {
            continue;
        }
        // A module instance takes only its params and dependency lists.
        let dependency_field = |name: &str| name == bit::dag::DEPENDS_ON_FIELD || name == bit::dag::AFTER_FIELD;
        entries.push(SchemaEntry::Resource {
            name: display_name.clone(),
            schema: schema.clone(),
            shared: shared_fields(schema, dependency_field),
        });
    }

    if entries.is_empty()
        && let Some(f) = filter
    {
        eprintln!("{} unknown resource/function: {f}", error_label());
        process::exit(1);
    }

    entries
}

/// The engine fields that `accepts` admits and the resource doesn't declare.
///
/// A resource's own field of the same name wins, since the loader checks
/// against that one.
fn shared_fields(schema: &ResourceSchema, accepts: impl Fn(&str) -> bool) -> Vec<(String, StructField)> {
    bit::dag::engine_fields()
        .fields
        .into_iter()
        .filter(|(name, _)| accepts(name) && schema.inputs.field(name).is_none())
        .map(|(name, field)| {
            let typ = bit::value::Type::Optional(Box::new(field.typ.clone()));
            (name, StructField { typ, ..field })
        })
        .collect()
}

fn print_schema(
    registry: &ProviderRegistry,
    import_roots: &[bit::import::ImportRoot],
    filter: Option<&str>,
    quiet: bool,
) {
    let entries = collect_schema_entries(registry, import_roots, filter);
    if quiet {
        return;
    }
    for (i, entry) in entries.iter().enumerate() {
        if i == 0 && matches!(entry, SchemaEntry::Builtin(_)) {
            println!("{}\n", "Builtins".bold());
        } else if i > 0
            && (matches!(entries[i - 1], SchemaEntry::Resource { .. }) || matches!(entry, SchemaEntry::Resource { .. }))
        {
            println!();
        }
        match entry {
            SchemaEntry::Resource { name, schema, shared } => print_resource_schema(name, schema, shared),
            SchemaEntry::Function { name, signature } => print_function_schema(name, signature),
            SchemaEntry::Builtin(signature) => print_builtin_schema(signature),
        }
    }
}

fn print_schema_json(
    registry: &ProviderRegistry,
    import_roots: &[bit::import::ImportRoot],
    filter: Option<&str>,
    quiet: bool,
) {
    let entries = collect_schema_entries(registry, import_roots, filter);
    if !quiet {
        println!("{}", render_schema_json(&entries));
    }
}

fn render_schema_json(entries: &[SchemaEntry]) -> String {
    #[derive(serde::Serialize)]
    struct ResourceEntry<'a> {
        name: &'a str,
        #[serde(flatten)]
        schema: &'a ResourceSchema,
    }

    #[derive(serde::Serialize)]
    struct SharedField<'a> {
        name: &'a str,
        #[serde(flatten)]
        field: &'a StructField,
        shared: bool,
    }

    #[derive(serde::Serialize)]
    struct FunctionParam<'a> {
        name: &'a str,
        #[serde(flatten)]
        field: &'a StructField,
    }

    #[derive(serde::Serialize)]
    struct FunctionEntry<'a> {
        name: &'a str,
        kind: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        description: Option<&'a str>,
        params: Vec<FunctionParam<'a>>,
        returns: String,
    }

    #[derive(serde::Serialize)]
    struct BuiltinEntry<'a> {
        name: &'a str,
        kind: &'static str,
        origin: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        description: Option<&'a str>,
        params: Vec<FunctionParam<'a>>,
        returns: String,
    }

    #[derive(Default, serde::Serialize)]
    struct SchemaSection {
        functions: Vec<serde_json::Value>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        resources: Vec<serde_json::Value>,
    }

    let mut sections: std::collections::BTreeMap<&str, SchemaSection> = std::collections::BTreeMap::new();
    for entry in entries {
        match entry {
            SchemaEntry::Resource { name, schema, shared } => {
                let section = name.split('.').next().unwrap_or(name);
                let mut resource =
                    serde_json::to_value(ResourceEntry { name, schema }).expect("JSON serialization failed");
                let fields = resource["inputs"]["fields"]
                    .as_array_mut()
                    .expect("resource inputs serialize fields as an array");
                fields.extend(shared.iter().map(|(name, field)| {
                    serde_json::to_value(SharedField {
                        name,
                        field,
                        shared: true,
                    })
                    .expect("JSON serialization failed")
                }));
                sections.entry(section).or_default().resources.push(resource);
            }
            SchemaEntry::Function { name, signature } => {
                let section = name.split('.').next().unwrap_or(name);
                let function = FunctionEntry {
                    name,
                    kind: "function",
                    description: signature.description.as_deref(),
                    params: signature
                        .params
                        .iter()
                        .map(|(name, field)| FunctionParam { name, field })
                        .collect(),
                    returns: signature.returns.to_string(),
                };
                sections
                    .entry(section)
                    .or_default()
                    .functions
                    .push(serde_json::to_value(function).expect("JSON serialization failed"));
            }
            SchemaEntry::Builtin(signature) => {
                let function = BuiltinEntry {
                    name: &signature.name,
                    kind: "function",
                    origin: "builtin",
                    description: signature.description.as_deref(),
                    params: signature
                        .params
                        .iter()
                        .map(|(name, field)| FunctionParam { name, field })
                        .collect(),
                    returns: signature.returns.to_string(),
                };
                sections
                    .entry("builtins")
                    .or_default()
                    .functions
                    .push(serde_json::to_value(function).expect("JSON serialization failed"));
            }
        }
    }
    serde_json::to_string_pretty(&sections).expect("JSON serialization failed")
}

fn print_resource_schema(name: &str, schema: &ResourceSchema, shared: &[(String, StructField)]) {
    use bit::provider::ResourceKind;

    let kind_label = match schema.kind {
        ResourceKind::Build => "build",
        ResourceKind::Test => "test",
    };

    let desc = schema.inputs.description.as_deref().unwrap_or("");
    println!("{} ({}) — {}", name.bold(), kind_label.dim(), desc);

    if !schema.inputs.fields.is_empty() || !shared.is_empty() {
        println!("  {}:", "Inputs".bold());
        for (field_name, f) in &schema.inputs.fields {
            println!("    {}", format_input_field(field_name, f, false));
        }
        for (field_name, f) in shared {
            println!("    {}", format_input_field(field_name, f, true));
        }
    }

    if !schema.outputs.fields.is_empty() {
        println!("  {}:", "Outputs".bold());
        for (field_name, f) in &schema.outputs.fields {
            match &f.description {
                Some(desc) => {
                    println!("    {} ({}) — {}", field_name, f.typ.to_string().cyan(), desc.dim())
                }
                None => println!("    {} ({})", field_name, f.typ.to_string().cyan()),
            }
        }
    }
}

fn format_input_field(name: &str, f: &StructField, shared: bool) -> String {
    let def = f
        .default
        .as_ref()
        .map(|v| format!(" = {}", v.to_literal()))
        .unwrap_or_default();
    let shared = if shared {
        format!(", {}", "shared".magenta())
    } else {
        String::new()
    };
    let line = format!("{name} ({}{}{shared})", f.typ.to_string().cyan(), def.dim());
    match &f.description {
        Some(desc) => format!("{line} — {}", desc.dim()),
        None => line,
    }
}

fn print_function_schema(name: &str, signature: &FuncSignature) {
    let display = format_function_signature(name, signature);
    match &signature.description {
        Some(description) => println!("{} — {}", display.bold(), description.dim()),
        None => println!("{}", display.bold()),
    }
}

fn print_builtin_schema(signature: &FuncSignature) {
    print_function_schema(&signature.name, signature);
}

fn format_function_signature(name: &str, signature: &FuncSignature) -> String {
    let params = signature
        .params
        .iter()
        .map(|(name, field)| format!("{name}: {}", field.typ))
        .collect::<Vec<_>>()
        .join(", ");
    format!("{name}({params}) -> {}", signature.returns)
}

/// Walk every resolved `ImportRoot` for module files and derive their
/// schemas. With one provider per root, each root contributes a single
/// provider; provider-name conflicts are already rejected at import
/// resolution time.
fn scan_module_schemas(
    import_roots: &[bit::import::ImportRoot],
) -> Vec<(String, String, bit::provider::ResourceSchema)> {
    let mut results: Vec<(String, String, bit::provider::ResourceSchema)> = Vec::new();
    for root in import_roots {
        for (resource, schema) in scan_one_provider(&root.path) {
            // The default resource is called bare, by the provider's name,
            // which an `as` alias may have changed.
            let display = if root.default_resource == resource {
                root.provider.clone()
            } else {
                format!("{}.{resource}", root.provider)
            };
            results.push((display, resource, schema));
        }
    }
    results.sort_by(|a, b| a.0.cmp(&b.0));
    results
}

/// Yield `(resource, schema)` for every `<resource>.bit` file at the root of
/// `provider_dir`.
fn scan_one_provider(provider_dir: &std::path::Path) -> Vec<(String, bit::provider::ResourceSchema)> {
    use bit::provider::{ResourceKind, ResourceSchema, StructField, StructType};

    let Ok(entries) = std::fs::read_dir(provider_dir) else {
        return vec![];
    };
    let mut results = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("bit") {
            continue;
        }
        let Some(resource_name) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        // Skip BUILD.bit — it's the author's own test rig, not an exposed resource.
        if resource_name == "BUILD" {
            continue;
        }
        let Ok(source) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(module) = bit::parser::parse(&source, &path.display().to_string()) else {
            continue;
        };

        let mut inputs = Vec::new();
        let mut outputs = Vec::new();
        for stmt in &module.statements {
            match stmt {
                bit::ast::Statement::Param(p) => {
                    let default = p
                        .default
                        .as_ref()
                        .and_then(|d| bit::expr::eval(d, &bit::expr::Scope::new()).ok());
                    let typ = if p.default.is_some() {
                        bit::value::Type::Optional(Box::new(p.typ.clone()))
                    } else {
                        p.typ.clone()
                    };
                    inputs.push((
                        p.name.clone(),
                        StructField {
                            typ,
                            default,
                            description: p.doc.clone(),
                        },
                    ));
                }
                bit::ast::Statement::Output(o) => {
                    outputs.push((
                        o.name.clone(),
                        StructField {
                            typ: bit::value::Type::String,
                            default: None,
                            description: o.doc.clone(),
                        },
                    ));
                }
                _ => {}
            }
        }

        results.push((
            resource_name.to_owned(),
            ResourceSchema {
                kind: ResourceKind::Build,
                inputs: StructType {
                    description: module.doc.or_else(|| Some(format!("Module from {}", path.display()))),
                    fields: inputs,
                },
                outputs: StructType {
                    description: None,
                    fields: outputs,
                },
            },
        ));
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> ProviderRegistry {
        default_registry(&Arc::new(FileTracker::new()))
    }

    /// The `--help` example must stay valid BUILD.bit, with its comments
    /// aligned in one column.
    #[test]
    fn help_example_parses_with_aligned_comments() {
        let help = Cli::command().render_long_help().to_string();
        let example = help
            .split_once("BUILD.bit example (illustrative):\n")
            .unwrap()
            .1
            .split_once("\nUse --schema")
            .unwrap()
            .0
            .lines()
            .map(|line| line.strip_prefix("  ").unwrap_or(line))
            .collect::<Vec<_>>()
            .join("\n");
        let comment_columns: Vec<_> = example
            .lines()
            .filter(|line| !line.trim_start().starts_with("# "))
            .filter_map(|line| line.find("# "))
            .collect();
        assert!(!comment_columns.is_empty());
        assert!(comment_columns.iter().all(|column| *column == comment_columns[0]));
        bit::parser::parse(&example, "BUILD.bit").unwrap();
    }

    #[test]
    fn invocation_arguments_attach_to_the_preceding_selector() {
        let parsed =
            parse_invocations(&["publish".into(), "tag=v1".into(), "deploy".into(), "query=a=b".into()]).unwrap();
        assert_eq!(parsed[0].name, "publish");
        assert_eq!(parsed[0].args, vec![("tag".into(), "v1".into())]);
        assert_eq!(parsed[1].name, "deploy");
        assert_eq!(parsed[1].args, vec![("query".into(), "a=b".into())]);
    }

    #[test]
    fn invocation_argument_requires_a_selector() {
        assert!(parse_invocations(&["tag=v1".into()]).is_err());
        assert!(parse_invocations(&["publish".into(), "bad.name=v1".into()]).is_err());
    }

    #[test]
    fn schema_includes_provider_functions() {
        let entries = collect_schema_entries(&registry(), &[], Some("go"));
        let contains = |expected| {
            entries.iter().any(|entry| match entry {
                SchemaEntry::Resource { name, .. } | SchemaEntry::Function { name, .. } => name == expected,
                SchemaEntry::Builtin(_) => false,
            })
        };
        assert!(contains("go.build"));
        assert!(contains("go.packages"));
    }

    #[test]
    fn schema_filter_matches_function_and_serializes_its_signature() {
        let entries = collect_schema_entries(&registry(), &[], Some("go.packages"));
        assert_eq!(entries.len(), 1);

        let json: serde_json::Value = serde_json::from_str(&render_schema_json(&entries)).unwrap();
        assert_eq!(json.as_object().unwrap().len(), 1);
        assert_eq!(json["go"]["functions"][0]["name"], "go.packages");
        assert_eq!(json["go"]["functions"][0]["kind"], "function");
        assert_eq!(
            json["go"]["functions"][0]["description"],
            "List Go packages matching a package pattern."
        );
        assert_eq!(json["go"]["functions"][0]["params"][0]["name"], "pattern");
        assert_eq!(json["go"]["functions"][0]["params"][0]["type"], "string");
        assert_eq!(json["go"]["functions"][0]["params"][1]["name"], "dir");
        assert_eq!(json["go"]["functions"][0]["params"][1]["type"], "string?");
        assert_eq!(json["go"]["functions"][0]["returns"], "[string]");

        let SchemaEntry::Function { name, signature } = &entries[0] else {
            panic!("expected function schema");
        };
        assert_eq!(
            format_function_signature(name, signature),
            "go.packages(pattern: string, dir: string?) -> [string]"
        );
    }

    #[test]
    fn schema_reports_string_or_list_outputs() {
        for name in ["exec", "pnpm.run"] {
            let entries = collect_schema_entries(&registry(), &[], Some(name));
            let json: serde_json::Value = serde_json::from_str(&render_schema_json(&entries)).unwrap();
            let provider = name.split('.').next().unwrap();
            let resource = json[provider]["resources"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["name"] == name)
                .unwrap();
            let output = resource["inputs"]["fields"]
                .as_array()
                .unwrap()
                .iter()
                .find(|field| field["name"] == "outputs")
                .unwrap();
            assert_eq!(output["type"], "(string | [string])?", "{name}");
        }
    }

    #[test]
    fn schema_includes_every_registered_builtin_and_filters_by_name() {
        let entries = collect_schema_entries(&registry(), &[], None);
        let listed: Vec<_> = entries
            .iter()
            .filter_map(|entry| match entry {
                SchemaEntry::Builtin(signature) => Some(signature.name.as_str()),
                _ => None,
            })
            .collect();
        let registered: Vec<_> = bit::expr::builtin_functions()
            .into_iter()
            .map(|signature| signature.name)
            .collect();
        assert_eq!(listed, registered);

        let filtered = collect_schema_entries(&registry(), &[], Some("env"));
        assert_eq!(filtered.len(), 1);
        let json: serde_json::Value = serde_json::from_str(&render_schema_json(&filtered)).unwrap();
        assert_eq!(json.as_object().unwrap().len(), 1);
        assert_eq!(json["builtins"]["functions"][0]["name"], "env");
        assert_eq!(json["builtins"]["functions"][0]["kind"], "function");
        assert_eq!(json["builtins"]["functions"][0]["origin"], "builtin");
        assert_eq!(json["builtins"]["functions"][0]["params"][0]["name"], "name");
        assert_eq!(json["builtins"]["functions"][0]["params"][1]["type"], "any?");
        assert_eq!(json["builtins"]["functions"][0]["returns"], "string | any");

        let unique = collect_schema_entries(&registry(), &[], Some("uniq"));
        let json: serde_json::Value = serde_json::from_str(&render_schema_json(&unique)).unwrap();
        assert_eq!(json["builtins"]["functions"][0]["params"][0]["type"], "[any]");
        assert_eq!(json["builtins"]["functions"][0]["returns"], "[any]");
    }

    #[test]
    fn schema_json_groups_builtins_and_providers() {
        let entries = collect_schema_entries(&registry(), &[], None);
        let json: serde_json::Value = serde_json::from_str(&render_schema_json(&entries)).unwrap();
        assert_eq!(
            json["builtins"]["functions"].as_array().unwrap().len(),
            bit::expr::builtin_functions().len()
        );
        assert!(json["builtins"].get("resources").is_none());
        assert!(
            json["docker"]["resources"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["name"] == "docker.image")
        );
        assert!(json["docker"]["functions"].is_array());
    }
}
