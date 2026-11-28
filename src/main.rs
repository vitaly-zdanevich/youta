//! Command-line entry point for Youta.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context, Result, bail};
use clap::{CommandFactory, Parser, Subcommand};

use youta::config::Config;
use youta::diagnostics::{ExternalHelper, ExternalHelperKind};
#[cfg(feature = "tui")]
use youta::persistence::StateStore;
use youta::persistence::{ANOTHER_INSTANCE_MESSAGE, PersistenceError};
#[cfg(feature = "yt-dlp")]
use youta::playback::ytdlp::{YtDlp, YtDlpConfig};
use youta::providers::{SearchItem, SearchRequest, SearchTarget, configured_youtube_provider};
#[cfg(feature = "summary")]
use youta::video_summary::CodexVideoSummarizer;

/// Explicit startup target supplied as a positional argument without a subcommand.
#[derive(Clone, Debug, Eq, PartialEq)]
enum StartupTarget {
    /// Complete credential-free HTTP(S) URL to browse in the Web tab.
    WebUrl(url::Url),
    /// Supported local audio, video, or tracker file path to open and play in Local.
    LocalFile(PathBuf),
}

/// Low-resource terminal `YouTube` audio player using `yt-dlp`.
#[derive(Debug, Parser)]
#[command(
    author,
    version,
    about = "Low-resource terminal YouTube audio player using yt-dlp",
    long_about = None,
    subcommand_precedence_over_arg = true
)]
struct Cli {
    /// Print the complete MIT license notice and exit.
    #[arg(long, global = true)]
    license: bool,

    /// Use this directory instead of the platform Youta configuration folder.
    #[arg(long, global = true, value_name = "PATH")]
    config_dir: Option<PathBuf>,

    /// Play this local media file in Local, or open an HTTP(S) page in Web without starting playback.
    #[arg(value_name = "FILE_OR_URL", value_parser = startup_target_value_parser())]
    startup_target: Option<StartupTarget>,

    /// Operation to run. With no command, Youta opens the terminal UI.
    #[command(subcommand)]
    command: Option<CliCommand>,
}

#[derive(Debug, Subcommand)]
enum CliCommand {
    /// Open the interactive terminal player.
    Tui,
    /// Search `YouTube` through the configured official API or Invidious.
    #[command(about = "Search YouTube through the configured official API or Invidious")]
    Search {
        /// Text to search for.
        query: String,
        /// Search channel names instead of videos.
        #[arg(long)]
        channels: bool,
    },
    /// Check helpers, configuration, storage, and tracker decoder support.
    Doctor,
    /// Print non-secret effective configuration and state paths.
    Config,
    /// List the site extractors reported by the installed yt-dlp.
    Extractors,
}

/// Keeps positional target conflicts separate from globally reusable options.
fn parse_cli_from<I, T>(arguments: I) -> std::result::Result<Cli, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let cli = Cli::try_parse_from(arguments)?;
    if cli.startup_target.is_some() && cli.command.is_some() {
        return Err(Cli::command().error(
            clap::error::ErrorKind::ArgumentConflict,
            "a startup file or URL cannot be combined with a subcommand",
        ));
    }
    Ok(cli)
}

/// Preserves exact non-UTF-8 Unix filenames while validating startup URLs and paths.
fn startup_target_value_parser() -> clap::builder::ValueParser {
    use clap::builder::TypedValueParser as _;

    clap::builder::ValueParser::new(
        clap::builder::OsStringValueParser::new().try_map(parse_startup_target),
    )
}

/// Returns whether `text` begins with an RFC 3986 URL scheme followed by `://`.
///
/// Requiring `://` distinguishes URL schemes (`http://`, `file:///`, `ftp://`)
/// from Windows drive prefixes (`C:\track.mp3`) and Unix filenames containing
/// colons (`2026-11-28 14:20:00.mp3`).
fn has_explicit_url_scheme(text: &str) -> bool {
    let Some((scheme, _)) = text.split_once("://") else {
        return false;
    };
    let mut bytes = scheme.bytes();
    bytes
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic())
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'))
}

/// Parses one explicit local media file path or credential-free HTTP(S) URL.
fn parse_startup_target(value: std::ffi::OsString) -> std::result::Result<StartupTarget, String> {
    let invalid = || {
        "enter a supported local media file path or a complete credential-free http:// or https:// URL"
            .to_owned()
    };
    if value.is_empty() {
        return Err(invalid());
    }
    if let Some(text) = value.to_str()
        && has_explicit_url_scheme(text)
    {
        return parse_startup_url(text)
            .map(StartupTarget::WebUrl)
            .map_err(|_| invalid());
    }
    let path = PathBuf::from(value);
    if youta::local_browser::classify_local_file(&path)
        .is_some_and(youta::local_browser::LocalEntryKind::is_playable)
    {
        Ok(StartupTarget::LocalFile(path))
    } else {
        Err(invalid())
    }
}

/// Parses one explicit HTTP(S) page without accepting browser credentials.
fn parse_startup_url(value: &str) -> std::result::Result<url::Url, String> {
    let invalid = || "enter a complete credential-free http:// or https:// URL".to_owned();
    let url = url::Url::parse(value).map_err(|_| invalid())?;
    #[cfg(feature = "web-browser")]
    youta::web_browser::validate_web_url(&url).map_err(|_| invalid())?;
    #[cfg(not(feature = "web-browser"))]
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.as_str().len() > 16 * 1024
        || url.as_str().chars().any(char::is_control)
    {
        return Err(invalid());
    }
    Ok(url)
}

/// Rejects unavailable startup targets before configuration or terminal side effects.
fn ensure_startup_target_supported(startup_target: Option<&StartupTarget>) -> Result<()> {
    match startup_target {
        Some(StartupTarget::WebUrl(_)) => {
            if !cfg!(feature = "web-browser") {
                bail!(
                    "opening a startup URL requires the `web-browser` feature; this build does not include Web browsing"
                );
            }
            if !cfg!(feature = "tui") {
                bail!(
                    "opening a startup URL requires the `tui` feature; this build does not include the terminal UI"
                );
            }
        }
        Some(StartupTarget::LocalFile(_)) => {
            if !cfg!(feature = "local-browser") {
                bail!(
                    "playing a startup local file requires the `local-browser` feature; this build does not include Local browsing"
                );
            }
            if !cfg!(feature = "tui") {
                bail!(
                    "playing a startup local file requires the `tui` feature; this build does not include the terminal UI"
                );
            }
        }
        None => {}
    }
    Ok(())
}

/// User-facing startup file error printed directly without a crash report.
#[derive(Debug)]
struct StartupLocalFileError(youta::local_browser::LocalBrowserError);

impl std::fmt::Display for StartupLocalFileError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, formatter)
    }
}

impl std::error::Error for StartupLocalFileError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

/// Canonicalizes and validates a startup local media file before opening state or the terminal.
fn resolve_startup_target(target: Option<StartupTarget>) -> Result<Option<StartupTarget>> {
    match target {
        Some(StartupTarget::LocalFile(path)) => {
            youta::local_browser::resolve_playable_local_file(&path)
                .map(|canonical| Some(StartupTarget::LocalFile(canonical)))
                .map_err(|error| anyhow::Error::new(StartupLocalFileError(error)))
        }
        other => Ok(other),
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            if is_another_instance_error(&error) {
                eprintln!("{ANOTHER_INSTANCE_MESSAGE}");
            } else if let Some(startup_error) = error.downcast_ref::<StartupLocalFileError>() {
                eprintln!("error: {startup_error}");
            } else {
                let report = youta::diagnostics::DiagnosticReport::capture_error(
                    error.as_ref(),
                    probe_diagnostic_helpers(
                        PathBuf::from("mpv"),
                        PathBuf::from("yt-dlp"),
                        PathBuf::from("cava"),
                        PathBuf::from("fpcalc"),
                        None,
                    ),
                );
                eprintln!("{}", report.render());
            }
            ExitCode::FAILURE
        }
    }
}

/// Identifies the expected conflict raised when another process owns the state lock.
///
/// The downcast remains valid through the context added by [`run_tui`], so
/// unrelated persistence and startup errors continue through full diagnostics.
fn is_another_instance_error(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<PersistenceError>(),
        Some(PersistenceError::FileStateAlreadyOpen)
    )
}

fn probe_diagnostic_helpers(
    mpv_executable: PathBuf,
    yt_dlp_executable: PathBuf,
    cava_executable: PathBuf,
    fpcalc_executable: PathBuf,
    codex_executable: Option<PathBuf>,
) -> Vec<ExternalHelper> {
    let helpers = vec![
        (ExternalHelperKind::Mpv, Some(mpv_executable)),
        (ExternalHelperKind::YtDlp, Some(yt_dlp_executable)),
        (ExternalHelperKind::Ffmpeg, Some(PathBuf::from("ffmpeg"))),
        (ExternalHelperKind::Ffprobe, Some(PathBuf::from("ffprobe"))),
    ];
    #[cfg(feature = "ascii-visualizer")]
    let helpers = {
        let mut helpers = helpers;
        helpers.push((ExternalHelperKind::Cava, Some(cava_executable)));
        helpers
    };
    #[cfg(not(feature = "ascii-visualizer"))]
    let _ = cava_executable;
    #[cfg(feature = "local-archives")]
    let helpers = {
        let mut helpers = helpers;
        helpers.push((ExternalHelperKind::Unrar, Some(PathBuf::from("unrar"))));
        helpers
    };
    #[cfg(feature = "acoustid")]
    let helpers = {
        let mut helpers = helpers;
        helpers.push((ExternalHelperKind::Fpcalc, Some(fpcalc_executable)));
        helpers
    };
    #[cfg(not(feature = "acoustid"))]
    let _ = fpcalc_executable;
    #[cfg(feature = "summary")]
    let helpers = {
        let mut helpers = helpers;
        if let Some(codex_executable) = codex_executable {
            helpers.push((ExternalHelperKind::Codex, Some(codex_executable)));
        }
        helpers
    };
    #[cfg(not(feature = "summary"))]
    let _ = codex_executable;
    ExternalHelper::probe_many(helpers)
}

fn run() -> Result<()> {
    let cli = parse_cli_from(std::env::args_os()).unwrap_or_else(|error| error.exit());
    if cli.license {
        print!("{}", youta::LICENSE_TEXT);
        return Ok(());
    }
    ensure_startup_target_supported(cli.startup_target.as_ref())?;
    let startup_target = resolve_startup_target(cli.startup_target)?;
    let config = if let Some(directory) = cli.config_dir {
        Config::load_from_dir(directory)
    } else {
        Config::load()
    }
    .context("cannot load Youta configuration")?;

    match cli.command.unwrap_or(CliCommand::Tui) {
        CliCommand::Tui => run_tui(config, startup_target),
        CliCommand::Search { query, channels } => run_search(&config, &query, channels),
        CliCommand::Doctor => run_doctor(&config),
        CliCommand::Config => {
            print_config(&config);
            Ok(())
        }
        CliCommand::Extractors => list_extractors(&config),
    }
}

#[cfg(feature = "tui")]
fn run_tui(config: Config, startup_target: Option<StartupTarget>) -> Result<()> {
    use std::io::IsTerminal as _;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::{Arc, Mutex};

    use youta::app::AppController;
    use youta::diagnostics::{DiagnosticReport, format_panic};
    use youta::tui::UiSettings;

    let diagnostic_mpv = config.providers.mpv_executable.clone();
    let diagnostic_yt_dlp = config.providers.yt_dlp_executable.clone();
    let diagnostic_cava = config.providers.cava_executable.clone();
    let diagnostic_fpcalc = config.providers.fpcalc_executable.clone();
    let diagnostic_codex = selected_codex_program(&config);
    let (provider, provider_startup_error) = match configured_youtube_provider(&config.providers) {
        Ok(provider) => (provider, None),
        Err(error) => (None, Some(error)),
    };
    let playback_factory = youta::playback::configured_playback_factory(&config);
    let store = StateStore::open(&config).context("cannot open restart-safe state")?;
    let settings = UiSettings {
        show_hotkeys: config.ui.show_button_hotkeys,
        funny_mode: config.ui.dos_rpg_mode,
        thumbnails: config.ui.thumbnails,
        thumbnail_height: config.ui.thumbnail_height,
        prefetch_search_thumbnails: config.ui.prefetch_search_thumbnails,
        thumbnail_cache_dir: Some(config.activity_thumbnail_dir()),
        ffmpeg_executable: config.providers.ffmpeg_executable.clone(),
        ..UiSettings::default()
    };
    let shutdown_git_sync = config
        .persistence
        .git_commit_on_change
        .then(|| config.config_dir().to_path_buf());
    let mut controller = AppController::new(config, store, provider, playback_factory);
    if std::io::stdout().is_terminal() {
        match startup_target {
            #[cfg(feature = "web-browser")]
            Some(StartupTarget::WebUrl(url)) => {
                controller
                    .open_web_url(url)
                    .context("cannot open the startup Web URL")?;
            }
            #[cfg(feature = "local-browser")]
            Some(StartupTarget::LocalFile(path)) => {
                controller
                    .play_local_file(&path)
                    .context("cannot play the startup local file")?;
            }
            #[cfg(not(all(feature = "web-browser", feature = "local-browser")))]
            Some(_) => {}
            None => {}
        }
    }
    if let Some(error) = provider_startup_error {
        let report = DiagnosticReport::capture_error(
            &error,
            probe_diagnostic_helpers(
                diagnostic_mpv.clone(),
                diagnostic_yt_dlp.clone(),
                diagnostic_cava.clone(),
                diagnostic_fpcalc.clone(),
                diagnostic_codex.clone(),
            ),
        )
        .render();
        controller.show_diagnostic_report("YouTube provider configuration failed", report);
    }
    let panic_report = Arc::new(Mutex::new(None::<DiagnosticReport>));
    let hook_report = Arc::clone(&panic_report);
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic_info| {
        let message = format_panic(panic_info);
        let report = DiagnosticReport::capture_message(message, Vec::<ExternalHelper>::new());
        if let Ok(mut slot) = hook_report.lock() {
            *slot = Some(report);
        }
    }));
    let run_result = catch_unwind(AssertUnwindSafe(|| {
        youta::tui::run(&mut controller, &settings)
    }));
    std::panic::set_hook(previous_hook);

    match run_result {
        Ok(Ok(())) => {
            let synchronization =
                finalize_before_sync(controller, AppController::shutdown_for_exit, || {
                    shutdown_git_sync
                        .as_deref()
                        .map(youta::git_sync::sync_config_root)
                        .transpose()
                });
            match synchronization {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => eprintln!("Youta Git synchronization failed: {error}"),
                Err(error) => {
                    eprintln!(
                        "Youta state persistence failed; automatic Git synchronization was skipped: {error}"
                    );
                }
            }
            Ok(())
        }
        Ok(Err(error)) => {
            let helpers = probe_diagnostic_helpers(
                diagnostic_mpv.clone(),
                diagnostic_yt_dlp.clone(),
                diagnostic_cava.clone(),
                diagnostic_fpcalc.clone(),
                diagnostic_codex.clone(),
            );
            let report = DiagnosticReport::capture_error(&error, helpers).render();
            controller.enter_fatal_diagnostic_mode("Terminal UI failed", report);
            let _ = catch_unwind(AssertUnwindSafe(|| {
                youta::tui::run(&mut controller, &settings)
            }));
            Err(error).context("terminal UI failed")
        }
        Err(payload) => {
            let report = panic_report
                .lock()
                .ok()
                .and_then(|mut report| report.take())
                .unwrap_or_else(|| {
                    DiagnosticReport::capture_message(
                        panic_payload_message(payload.as_ref()),
                        Vec::<ExternalHelper>::new(),
                    )
                })
                .with_external_helpers(probe_diagnostic_helpers(
                    diagnostic_mpv,
                    diagnostic_yt_dlp,
                    diagnostic_cava,
                    diagnostic_fpcalc,
                    diagnostic_codex,
                ))
                .render();
            controller.enter_fatal_diagnostic_mode("Youta panicked", report);
            let _ = catch_unwind(AssertUnwindSafe(|| {
                youta::tui::run(&mut controller, &settings)
            }));
            bail!("terminal UI panicked; Youta displayed a diagnostic report")
        }
    }
}

/// Durably shuts down and drops an owner before invoking a synchronization callback.
///
/// Dropping the owner before `synchronize` releases resources such as the
/// human-readable state lock. A shutdown error drops the owner but returns
/// without invoking `synchronize`.
#[cfg(feature = "tui")]
fn finalize_before_sync<T, Shutdown, Synchronize, Output, Error>(
    mut owner: T,
    shutdown: Shutdown,
    synchronize: Synchronize,
) -> Result<Output, Error>
where
    Shutdown: FnOnce(&mut T) -> Result<(), Error>,
    Synchronize: FnOnce() -> Output,
{
    shutdown(&mut owner)?;
    drop(owner);
    Ok(synchronize())
}

#[cfg(feature = "tui")]
fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "non-string panic payload (contents omitted)".to_owned()
    }
}

#[cfg(not(feature = "tui"))]
fn run_tui(_config: Config, _startup_target: Option<StartupTarget>) -> Result<()> {
    bail!("this build does not include the `tui` feature")
}

fn run_search(config: &Config, query: &str, channels: bool) -> Result<()> {
    let provider = configured_youtube_provider(&config.providers)?.context(
        "configure providers.youtube_api_key or providers.invidious_base_url before searching YouTube",
    )?;
    let target = if channels {
        SearchTarget::Channels
    } else {
        SearchTarget::Videos
    };
    let page = provider
        .search(&SearchRequest::new(query, target))
        .context("YouTube search failed")?;
    for item in page.items {
        match item {
            SearchItem::Video(video) => {
                println!(
                    "{}\t{}\t{}",
                    video.video_id,
                    video.title,
                    video
                        .webpage_url
                        .map_or_else(String::new, |url| url.to_string())
                );
            }
            SearchItem::Channel(channel) => {
                println!(
                    "{}\t{}\t{}",
                    channel.channel_id,
                    channel.name,
                    channel
                        .webpage_url
                        .map_or_else(String::new, |url| url.to_string())
                );
            }
            SearchItem::PodcastEpisode(_) => {
                bail!("the configured YouTube provider returned an RSS podcast episode");
            }
        }
    }
    Ok(())
}

fn list_extractors(config: &Config) -> Result<()> {
    #[cfg(feature = "yt-dlp")]
    {
        let client = YtDlp::new(YtDlpConfig {
            executable: config.providers.yt_dlp_executable.clone(),
            ..YtDlpConfig::default()
        });
        for extractor in client
            .extractors()
            .context("cannot list yt-dlp extractors")?
        {
            println!("{extractor}");
        }
        Ok(())
    }
    #[cfg(not(feature = "yt-dlp"))]
    {
        let _ = config;
        bail!("this build does not include the `yt-dlp` feature")
    }
}

#[derive(Clone, Debug)]
struct HelperCheck {
    name: &'static str,
    executable: PathBuf,
    arguments: &'static [&'static str],
    required: bool,
}

/// Resolves the selected Codex executable exactly as the summary worker does.
///
/// In particular, a bare `codex` may resolve to npm's `codex.cmd` shim on
/// Windows. An Off backend returns [`None`] and therefore performs no probe.
fn selected_codex_program(config: &Config) -> Option<PathBuf> {
    #[cfg(feature = "summary")]
    {
        (config.video_summary.backend == youta::config::VideoSummaryBackend::Codex).then(|| {
            PathBuf::from(
                CodexVideoSummarizer::new(config.video_summary.codex_executable.clone()).program(),
            )
        })
    }
    #[cfg(not(feature = "summary"))]
    {
        let _ = config;
        None
    }
}

/// Returns actionable package guidance for an unavailable external helper.
#[cfg(any(feature = "acoustid", feature = "ascii-visualizer"))]
fn helper_install_guidance(name: &str) -> Option<&'static str> {
    match name {
        #[cfg(feature = "ascii-visualizer")]
        "cava" => Some(youta::ascii_visualizer::CAVA_INSTALL_GUIDANCE),
        #[cfg(feature = "acoustid")]
        "fpcalc" => Some(youta::audio_identification::FPCALC_INSTALL_GUIDANCE),
        _ => None,
    }
}

fn doctor_helper_checks(config: &Config) -> Vec<HelperCheck> {
    use youta::config::PlaybackBackend;

    let mut checks = Vec::with_capacity(7);
    if cfg!(feature = "backend-mpv") && config.playback.backend == PlaybackBackend::Mpv {
        checks.push(HelperCheck {
            name: "mpv",
            executable: config.providers.mpv_executable.clone(),
            arguments: &["--version"],
            required: true,
        });
    }
    if cfg!(feature = "yt-dlp") {
        checks.push(HelperCheck {
            name: "yt-dlp",
            executable: config.providers.yt_dlp_executable.clone(),
            arguments: &["--version"],
            required: true,
        });
    }
    if cfg!(feature = "ascii-visualizer") {
        checks.push(HelperCheck {
            name: "cava",
            executable: config.providers.cava_executable.clone(),
            arguments: &["-v"],
            required: true,
        });
    }
    if cfg!(feature = "acoustid") {
        checks.push(HelperCheck {
            name: "fpcalc",
            executable: config.providers.fpcalc_executable.clone(),
            arguments: &["-version"],
            required: config.providers.acoustid_client_key.is_some(),
        });
    }
    if let Some(executable) = selected_codex_program(config) {
        checks.push(HelperCheck {
            name: "codex",
            executable,
            arguments: &["--version"],
            required: true,
        });
    }
    checks.extend([
        HelperCheck {
            name: "ffmpeg",
            executable: config.providers.ffmpeg_executable.clone(),
            arguments: &["-version"],
            required: false,
        },
        HelperCheck {
            name: "ffprobe",
            executable: config.providers.ffprobe_executable.clone(),
            arguments: &["-version"],
            required: false,
        },
    ]);
    checks
}

fn run_doctor(config: &Config) -> Result<()> {
    use youta::config::PlaybackBackend;

    config
        .ensure_directories()
        .context("cannot prepare private Youta directories")?;
    println!("config directory: {}", config.config_dir().display());
    println!("state backend: {}", config.persistence.backend);
    println!("state directory: {}", config.state_dir().display());
    if config.persistence.backend == youta::config::PersistenceBackend::Sqlite {
        println!("SQLite database: {}", config.database_file().display());
    }
    println!("credentials file: {}", config.credentials_file().display());
    println!(
        "Invidious: {}",
        config
            .providers
            .invidious_base_url
            .as_ref()
            .map_or("not configured", |_| "configured")
    );
    println!(
        "YouTube Data API: {} (backend: {})",
        if config.providers.youtube_api_key.is_some() {
            "configured"
        } else {
            "not configured"
        },
        config.providers.youtube_backend
    );

    if !cfg!(feature = "backend-mpv") {
        println!("mpv: skipped (backend omitted at build time)");
    } else if config.playback.backend != PlaybackBackend::Mpv {
        println!("mpv: skipped (backend not selected)");
    }
    if !cfg!(feature = "yt-dlp") {
        println!("yt-dlp: skipped (feature omitted at build time)");
    }
    if !cfg!(feature = "ascii-visualizer") {
        println!("cava: skipped (ASCII visualizer feature omitted at build time)");
    }
    if !cfg!(feature = "acoustid") {
        println!("fpcalc: skipped (AcoustID feature omitted at build time)");
    }
    if !cfg!(feature = "summary") {
        println!("codex: skipped (summary feature omitted at build time)");
    } else if config.video_summary.backend != youta::config::VideoSummaryBackend::Codex {
        println!("codex: skipped (video summaries disabled at runtime)");
    }

    let mut missing_required = false;
    for check in doctor_helper_checks(config) {
        match helper_version(&check.executable, check.arguments) {
            Ok(version) => println!("{}: {version}", check.name),
            Err(error) => {
                println!("{}: unavailable ({error})", check.name);
                #[cfg(any(feature = "acoustid", feature = "ascii-visualizer"))]
                if let Some(guidance) = helper_install_guidance(check.name) {
                    println!("{guidance}");
                }
                missing_required |= check.required;
            }
        }
    }

    #[cfg(feature = "tracker-music")]
    {
        let tracker_decoder =
            youta::child_process::quiet(&mut Command::new(&config.providers.ffmpeg_executable))
                .args(["-hide_banner", "-demuxers"])
                .output()
                .ok()
                .filter(|output| output.status.success())
                .is_some_and(|output| {
                    String::from_utf8_lossy(&output.stdout)
                        .to_ascii_lowercase()
                        .contains("libopenmpt")
                });
        println!(
            "tracker replay through FFmpeg/libopenmpt: {}",
            if tracker_decoder {
                "available"
            } else {
                "not detected"
            }
        );
    }
    #[cfg(not(feature = "tracker-music"))]
    println!("tracker replay: skipped (feature omitted at build time)");
    println!(
        "Mirsoft plaintext HTTP: {} (user-selected default)",
        if config.providers.allow_insecure_http {
            "enabled"
        } else {
            "disabled"
        }
    );

    if missing_required {
        bail!("one or more required helpers are unavailable")
    }
    Ok(())
}

fn helper_version(executable: &Path, arguments: &[&str]) -> Result<String> {
    let output = youta::child_process::quiet(&mut Command::new(executable))
        .args(arguments)
        .output()
        .with_context(|| format!("cannot start {}", executable.display()))?;
    if !output.status.success() {
        bail!("exited with {}", output.status);
    }
    let text = if output.stdout.is_empty() {
        &output.stderr
    } else {
        &output.stdout
    };
    Ok(String::from_utf8_lossy(text)
        .lines()
        .next()
        .unwrap_or("version not reported")
        .trim()
        .to_owned())
}

fn print_config(config: &Config) {
    println!("config_dir = {}", config.config_dir().display());
    println!("config_file = {}", config.config_file().display());
    println!("credentials_file = {}", config.credentials_file().display());
    println!("persistence_backend = {}", config.persistence.backend);
    println!("state_dir = {}", config.state_dir().display());
    println!("runtime_dir = {}", config.runtime_dir().display());
    println!("cache_dir = {}", config.cache_dir().display());
    if config.persistence.backend == youta::config::PersistenceBackend::Sqlite {
        println!("database_file = {}", config.database_file().display());
    }
    println!(
        "subscriptions_file = {}",
        config.subscriptions_file().display()
    );
    println!("downloads_dir = {}", config.downloads_dir().display());
    println!("youtube_backend = {}", config.providers.youtube_backend);
    println!(
        "invidious_base_url = {}",
        config
            .providers
            .invidious_base_url
            .as_ref()
            .map_or("unset", url::Url::as_str)
    );
    println!(
        "peertube_instance_url = {}",
        config
            .providers
            .peertube_instance_url
            .as_ref()
            .map_or("unset", url::Url::as_str)
    );
    println!(
        "funkwhale_instance_url = {}",
        config
            .providers
            .funkwhale_instance_url
            .as_ref()
            .map_or("unset", url::Url::as_str)
    );
    println!(
        "allow_insecure_http = {}",
        config.providers.allow_insecure_http
    );
    println!(
        "yt_dlp_executable = {}",
        config.providers.yt_dlp_executable.display()
    );
    println!(
        "mpv_executable = {}",
        config.providers.mpv_executable.display()
    );
    println!(
        "cava_executable = {}",
        config.providers.cava_executable.display()
    );
    println!(
        "fpcalc_executable = {}",
        config.providers.fpcalc_executable.display()
    );
    for line in video_summary_config_lines(config) {
        println!("{line}");
    }
    println!(
        "youtube_api_key = {}",
        if config.providers.youtube_api_key.is_some() {
            "configured (redacted)"
        } else {
            "unset"
        }
    );
    println!(
        "mod_archive_api_key = {}",
        if config.providers.mod_archive_api_key.is_some() {
            "configured (redacted)"
        } else {
            "unset"
        }
    );
    println!(
        "acoustid_client_key = {}",
        if config.providers.acoustid_client_key.is_some() {
            "configured (redacted)"
        } else {
            "unset"
        }
    );
}

/// Renders the non-secret effective video-summary settings for `youta config`.
fn video_summary_config_lines(config: &Config) -> [String; 2] {
    let backend = if cfg!(feature = "summary") {
        config.video_summary.backend
    } else {
        youta::config::VideoSummaryBackend::Off
    };
    [
        format!("video_summary_backend = {backend}"),
        format!(
            "codex_executable = {}",
            config.video_summary.codex_executable.display()
        ),
    ]
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;
    #[cfg(feature = "summary")]
    use youta::config::VideoSummaryBackend;
    use youta::config::{Config, PlaybackBackend};

    #[cfg(any(feature = "acoustid", feature = "ascii-visualizer"))]
    use super::helper_install_guidance;
    use super::{doctor_helper_checks, video_summary_config_lines};

    /// One URL is an alternative to a subcommand, not an implicit search query.
    #[test]
    fn startup_url_cli_accepts_public_and_explicit_local_web_addresses() {
        for address in [
            "https://example.com/",
            "http://127.0.0.1:8000/music/",
            "http://192.168.1.20:8000/",
            "http://[::1]:8000/",
        ] {
            assert!(
                super::parse_cli_from(["youta", address]).is_ok(),
                "{address}"
            );
            assert!(
                super::parse_cli_from(["youta", "--config-dir", "/tmp/fixture", address]).is_ok()
            );
            assert!(super::parse_cli_from(["youta", address, "--license"]).is_ok());
        }
    }

    /// Existing commands and global options retain their parse behavior.
    #[test]
    fn startup_url_cli_preserves_existing_commands_and_global_options() {
        for arguments in [
            vec!["youta"],
            vec!["youta", "tui"],
            vec!["youta", "doctor"],
            vec!["youta", "config"],
            vec!["youta", "extractors"],
            vec!["youta", "search", "ambient music", "--channels"],
            vec!["youta", "--config-dir", "/tmp/fixture", "config"],
            vec!["youta", "doctor", "--config-dir", "/tmp/fixture"],
            vec!["youta", "--license"],
            vec!["youta", "tui", "--license"],
        ] {
            assert!(
                super::parse_cli_from(arguments.clone()).is_ok(),
                "{arguments:?}"
            );
        }
    }

    /// A startup address cannot consume subcommands or trailing positional data.
    #[test]
    fn startup_url_cli_rejects_ambiguous_and_unsafe_arguments() {
        for arguments in [
            vec!["youta", "https://example.com/", "tui"],
            vec!["youta", "tui", "https://example.com/"],
            vec!["youta", "https://example.com/", "https://second.example/"],
            vec!["youta", "https://example.com/", "search", "music"],
            vec!["youta", "file.mp3", "tui"],
            vec!["youta", "tui", "file.mp3"],
            vec!["youta", "first.mp3", "second.mp3"],
            vec!["youta", "file.mp3", "https://example.com/"],
            vec!["youta", "file:///etc/passwd"],
            vec!["youta", "file:///tmp/file.mp3"],
            vec!["youta", "ftp://example.com/music/"],
            vec!["youta", "ftp://example.com/file.mp3"],
            vec!["youta", "https://user:password@example.com/"],
            vec!["youta", "https://user:password@example.com/file.mp3"],
            vec!["youta", "notes.txt"],
            vec!["youta", "cover.jpg"],
            vec!["youta", "not-a-url"],
        ] {
            assert!(
                super::parse_cli_from(arguments.clone()).is_err(),
                "{arguments:?}"
            );
        }
    }

    /// Supported local media file paths parse independently of HTTP(S) URLs.
    #[test]
    fn startup_local_file_cli_accepts_playable_paths_and_global_options() {
        for path in [
            "file.mp3",
            "./file.MP3",
            "../music/01 track.flac",
            "/tmp/clip.mp4",
            "demo.mod",
            "2026-11-28 14:20:00.opus",
            r"C:\Music\track.mp3",
        ] {
            let cli = super::parse_cli_from(["youta", path]).expect(path);
            assert_eq!(
                cli.startup_target,
                Some(super::StartupTarget::LocalFile(std::path::PathBuf::from(
                    path
                )))
            );
            assert!(
                super::parse_cli_from(["youta", "--config-dir", "/tmp/fixture", path]).is_ok(),
                "{path}"
            );
            assert!(
                super::parse_cli_from(["youta", path, "--license"]).is_ok(),
                "{path}"
            );
        }

        let dashed = super::parse_cli_from(["youta", "--", "-leading.mp3"]).expect("dashed path");
        assert_eq!(
            dashed.startup_target,
            Some(super::StartupTarget::LocalFile(std::path::PathBuf::from(
                "-leading.mp3"
            )))
        );
    }

    #[cfg(unix)]
    #[test]
    fn startup_local_file_cli_preserves_non_utf8_unix_paths() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt as _;

        let raw = OsString::from_vec(b"/tmp/track-\xff.mp3".to_vec());
        let cli = super::parse_cli_from([OsString::from("youta"), raw.clone()])
            .expect("non-UTF-8 audio path");
        assert_eq!(
            cli.startup_target,
            Some(super::StartupTarget::LocalFile(std::path::PathBuf::from(
                raw
            )))
        );
    }
    #[test]
    fn doctor_checks_only_helpers_required_by_compiled_features() {
        let temporary = tempdir().expect("temporary directory");
        let config = Config::for_dir(temporary.path());
        let checks = doctor_helper_checks(&config);

        assert_eq!(
            checks.iter().any(|check| check.name == "mpv"),
            cfg!(feature = "backend-mpv")
        );
        assert_eq!(
            checks.iter().any(|check| check.name == "yt-dlp"),
            cfg!(feature = "yt-dlp")
        );
        assert_eq!(
            checks.iter().any(|check| check.name == "cava"),
            cfg!(feature = "ascii-visualizer")
        );
        assert_eq!(
            checks.iter().any(|check| check.name == "fpcalc"),
            cfg!(feature = "acoustid")
        );
        assert!(
            checks
                .iter()
                .filter(|check| check.required)
                .all(|check| matches!(check.name, "mpv" | "yt-dlp" | "cava"))
        );
    }

    #[cfg(feature = "ascii-visualizer")]
    #[test]
    fn doctor_requires_the_configured_cava_executable() {
        let temporary = tempdir().expect("temporary directory");
        let mut config = Config::for_dir(temporary.path());
        config.providers.cava_executable = "custom-cava".into();

        let check = doctor_helper_checks(&config)
            .into_iter()
            .find(|check| check.name == "cava")
            .expect("ASCII visualizer build must probe CAVA");
        assert!(check.required);
        assert_eq!(check.executable, std::path::Path::new("custom-cava"));
        assert_eq!(check.arguments, ["-v"]);
        assert!(
            helper_install_guidance("cava")
                .expect("CAVA install guidance")
                .contains("emerge media-sound/cava")
        );
    }

    #[test]
    fn doctor_does_not_require_mpv_when_native_backend_is_selected() {
        let temporary = tempdir().expect("temporary directory");
        let mut config = Config::for_dir(temporary.path());
        config.playback.backend = PlaybackBackend::Native;

        assert!(
            doctor_helper_checks(&config)
                .iter()
                .all(|check| check.name != "mpv")
        );
    }

    #[cfg(feature = "summary")]
    #[test]
    fn doctor_probes_codex_only_after_explicit_runtime_selection() {
        let temporary = tempdir().expect("temporary directory");
        let mut config = Config::for_dir(temporary.path());
        config.video_summary.codex_executable = "custom-codex".into();

        assert!(
            doctor_helper_checks(&config)
                .iter()
                .all(|check| check.name != "codex"),
            "the Off default must not launch even a Codex version probe"
        );

        config.video_summary.backend = VideoSummaryBackend::Codex;
        let check = doctor_helper_checks(&config)
            .into_iter()
            .find(|check| check.name == "codex")
            .expect("the selected Codex backend must be diagnosed");
        assert_eq!(check.executable, std::path::Path::new("custom-codex"));
        assert_eq!(check.arguments, ["--version"]);
        assert!(check.required);
    }

    #[test]
    fn config_output_names_the_effective_summary_backend_and_executable() {
        let temporary = tempdir().expect("temporary directory");
        let mut config = Config::for_dir(temporary.path());
        config.video_summary.codex_executable = "/opt/openai/bin/codex".into();
        #[cfg(feature = "summary")]
        {
            config.video_summary.backend = VideoSummaryBackend::Codex;
        }
        #[cfg(not(feature = "summary"))]
        {
            config.video_summary.backend = youta::config::VideoSummaryBackend::Codex;
        }

        assert_eq!(
            video_summary_config_lines(&config),
            [
                format!(
                    "video_summary_backend = {}",
                    if cfg!(feature = "summary") {
                        "codex"
                    } else {
                        "off"
                    }
                ),
                "codex_executable = /opt/openai/bin/codex".to_owned(),
            ]
        );
    }

    #[cfg(feature = "acoustid")]
    #[test]
    fn doctor_requires_configured_fpcalc_only_when_fingerprinting_is_enabled() {
        let temporary = tempdir().expect("temporary directory");
        let mut config = Config::for_dir(temporary.path());
        config.providers.fpcalc_executable = "custom-fpcalc".into();

        let optional = doctor_helper_checks(&config)
            .into_iter()
            .find(|check| check.name == "fpcalc")
            .expect("AcoustID build must probe fpcalc");
        assert!(!optional.required);
        assert_eq!(optional.executable, std::path::Path::new("custom-fpcalc"));
        assert_eq!(optional.arguments, ["-version"]);

        config.providers.acoustid_client_key = Some("fixture-client-key".to_owned());
        let required = doctor_helper_checks(&config)
            .into_iter()
            .find(|check| check.name == "fpcalc")
            .expect("configured AcoustID must retain fpcalc check");
        assert!(required.required);
    }

    #[cfg(feature = "acoustid")]
    #[test]
    fn doctor_install_guidance_is_scoped_to_fpcalc() {
        let guidance = helper_install_guidance("fpcalc").expect("fpcalc install guidance");

        for command in [
            "USE=tools emerge media-libs/chromaprint",
            "apt install libchromaprint-tools",
            "dnf install chromaprint-tools",
            "brew install chromaprint",
        ] {
            assert!(guidance.contains(command));
        }
        assert!(helper_install_guidance("mpv").is_none());
    }

    #[cfg(feature = "tui")]
    #[test]
    fn panic_payloads_are_bounded_to_string_data() {
        let text = "panic fixture".to_owned();
        assert_eq!(
            super::panic_payload_message(&text),
            "panic fixture".to_owned()
        );
        let opaque = 42_u64;
        assert_eq!(
            super::panic_payload_message(&opaque),
            "non-string panic payload (contents omitted)"
        );
    }

    #[cfg(feature = "tui")]
    #[test]
    fn graceful_exit_flushes_then_drops_lock_before_sync() {
        use std::cell::Cell;
        use std::cell::RefCell;
        use std::rc::Rc;

        struct LockedOwner {
            events: Rc<RefCell<Vec<&'static str>>>,
            lock_held: Rc<Cell<bool>>,
        }

        impl Drop for LockedOwner {
            fn drop(&mut self) {
                self.events.borrow_mut().push("drop");
                self.lock_held.set(false);
            }
        }

        let events = Rc::new(RefCell::new(Vec::new()));
        let lock_held = Rc::new(Cell::new(true));
        let owner = LockedOwner {
            events: Rc::clone(&events),
            lock_held: Rc::clone(&lock_held),
        };

        let outcome = super::finalize_before_sync(
            owner,
            |owner| {
                assert!(owner.lock_held.get(), "state lock disappeared before flush");
                owner.events.borrow_mut().push("flush");
                Ok::<_, &'static str>(())
            },
            || {
                assert!(!lock_held.get(), "Git ran while the state lock was held");
                events.borrow_mut().push("sync");
                youta::git_sync::GitSyncOutcome::NotRepository
            },
        )
        .expect("durable shutdown");

        assert_eq!(outcome, youta::git_sync::GitSyncOutcome::NotRepository);
        assert_eq!(*events.borrow(), ["flush", "drop", "sync"]);
    }

    #[cfg(feature = "tui")]
    #[test]
    fn graceful_exit_skips_sync_when_persistence_fails() {
        use std::cell::Cell;
        use std::rc::Rc;

        struct DropProbe(Rc<Cell<bool>>);

        impl Drop for DropProbe {
            fn drop(&mut self) {
                self.0.set(true);
            }
        }

        let dropped = Rc::new(Cell::new(false));
        let synchronized = Rc::new(Cell::new(false));
        let synchronized_by_callback = Rc::clone(&synchronized);
        let error = super::finalize_before_sync(
            DropProbe(Rc::clone(&dropped)),
            |_| Err::<(), _>("fixture persistence failure"),
            move || synchronized_by_callback.set(true),
        )
        .expect_err("persistence failure");

        assert_eq!(error, "fixture persistence failure");
        assert!(
            dropped.get(),
            "failed owner must still release its state lock"
        );
        assert!(
            !synchronized.get(),
            "Git callback must not run after persistence failure"
        );
    }

    #[cfg(feature = "tui")]
    #[test]
    fn graceful_exit_releases_real_state_lock_before_callback() {
        use youta::app::AppController;
        use youta::persistence::StateStore;

        let temporary = tempdir().expect("temporary directory");
        let config = Config::for_dir(temporary.path().join("youta"));
        let store = StateStore::open(&config).expect("initial state lock");
        let controller = AppController::new(config.clone(), store, None, None);

        let reopened =
            super::finalize_before_sync(controller, AppController::shutdown_for_exit, || {
                StateStore::open(&config)
            })
            .expect("durable controller shutdown")
            .expect("state lock released before callback");

        drop(reopened);
    }
}
