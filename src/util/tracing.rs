use crate::util::config_loader::ConfigLoader;
use crate::util::env_reader::EnvReader;
use crate::util::id_generator::iputil;
use anyhow::{Context, Result};
use opentelemetry::KeyValue;
use opentelemetry::global;
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_otlp::LogExporter;
use opentelemetry_otlp::MetricExporter;
use opentelemetry_otlp::SpanExporter;
use opentelemetry_otlp::WithExportConfig;
#[cfg(feature = "otlp-http")]
use opentelemetry_otlp::WithHttpConfig;
use opentelemetry_otlp::WithTonicConfig;
use opentelemetry_otlp::tonic_types;
use opentelemetry_sdk::logs::SdkLoggerProvider;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::SdkTracerProvider;
use opentelemetry_semantic_conventions::resource::{DEPLOYMENT_ENVIRONMENT_NAME, SERVICE_VERSION};
use serde::Deserialize;
#[cfg(feature = "otlp-http")]
use std::collections::HashMap;
use std::env;
use std::fs::File;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;
use tokio::sync::OnceCell;
use tracing::Subscriber;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::Layer;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::{filter, prelude::*};

// default name (fixed)
const APP_SERVICE_NAME: &str = env!("CARGO_PKG_NAME");
static GLOBAL_TRACER_PROVIDER: OnceCell<SdkTracerProvider> = OnceCell::const_new();
static GLOBAL_LOGGER_PROVIDER: OnceCell<SdkLoggerProvider> = OnceCell::const_new();
static GLOBAL_METER_PROVIDER: OnceCell<SdkMeterProvider> = OnceCell::const_new();

#[derive(Deserialize, Debug, PartialEq)]
pub struct LoggingConfig {
    pub app_name: Option<String>,
    pub level: Option<String>,
    pub file_name: Option<String>,
    pub file_dir: Option<String>,
    pub use_json: bool,
    pub use_stdout: bool,
}

impl LoggingConfig {
    pub fn new() -> Self {
        Self {
            app_name: None,
            level: None,
            file_name: None,
            file_dir: None,
            use_json: false,
            use_stdout: true,
        }
    }
}

impl Default for LoggingConfig {
    fn default() -> Self {
        tracing::info!("Use default LoggingConfig.");
        Self::new()
    }
}

/// Reads [`LoggingConfig`] from the variables `LOG_*`. One that cannot be read is replaced by its
/// default and reported on the standard error: there is no log yet to write a warning to.
pub struct LoggingConfigLoader;

impl LoggingConfigLoader {
    fn or_none<T>(read: Result<Option<T>>) -> Option<T> {
        read.unwrap_or_else(|e| {
            eprintln!("{e}; using the default");
            None
        })
    }
}

impl ConfigLoader for LoggingConfigLoader {
    type Loaded = LoggingConfig;

    fn load(env: &EnvReader) -> LoggingConfig {
        let default = LoggingConfig::new();
        LoggingConfig {
            app_name: Self::or_none(env.text("LOG_APP_NAME")),
            level: Self::or_none(env.value::<tracing::Level>("LOG_LEVEL"))
                .map(|level| level.to_string()),
            file_name: Self::or_none(env.text("LOG_FILE_NAME")),
            file_dir: Self::or_none(env.text("LOG_FILE_DIR")),
            use_json: Self::or_none(env.switch("LOG_USE_JSON")).unwrap_or(default.use_json),
            use_stdout: Self::or_none(env.switch("LOG_USE_STDOUT")).unwrap_or(default.use_stdout),
        }
    }
}

pub async fn init_from_env_and_filename(
    prefix: impl Into<String>,
    ext: impl Into<String>,
) -> Result<()> {
    let log_filename = create_filename_with_ip_postfix(prefix, ext);
    tracing_init(LoggingConfig {
        file_name: Some(log_filename),
        ..LoggingConfigLoader::load_from_env()
    })
    .await
}

pub fn shutdown_tracer_provider() {
    if let Some(provider) = GLOBAL_TRACER_PROVIDER.get() {
        let _ = provider.shutdown().inspect_err(|e| {
            eprintln!("failed to shutdown tracer provider: {e:?}");
        });
    }
    if let Some(provider) = GLOBAL_METER_PROVIDER.get() {
        let _ = provider.shutdown().inspect_err(|e| {
            eprintln!("failed to shutdown meter provider: {e:?}");
        });
    }
    if let Some(provider) = GLOBAL_LOGGER_PROVIDER.get() {
        let _ = provider.shutdown().inspect_err(|e| {
            eprintln!("failed to shutdown logger provider: {e:?}");
        });
    }
}

pub fn create_filename_with_ip_postfix(
    prefix: impl Into<String>,
    ext: impl Into<String>,
) -> String {
    // filename based on ip
    let ip = iputil::resolve_host_ipv4().unwrap_or(*iputil::IP_LOCAL);
    format!("{}_{:x}.{}", prefix.into(), u32::from(ip.ip()), ext.into())
}
/// [`LoggingConfigLoader::load_from_env`]. It does not fail, but callers expect a `Result`.
pub fn load_tracing_config_from_env() -> Result<LoggingConfig> {
    Ok(LoggingConfigLoader::load_from_env())
}
pub async fn tracing_init(conf: LoggingConfig) -> Result<()> {
    let layer = setup_layer_from_logging_config(&conf).await?;
    tracing::subscriber::set_global_default(layer).context("setting default subscriber failed")?;
    Ok(())
}
pub async fn tracing_init_from_env() -> Result<()> {
    tracing_init(LoggingConfigLoader::load_from_env()).await
}

// fn zipkin_tracer_from_env(app_service_name: String) -> Result<Tracer> {
//     let addr = env::var("ZIPKIN_ADDR").context("zipkin addr")?;
//     global::set_text_map_propagator(opentelemetry_zipkin::Propagator::new());
//     opentelemetry_zipkin::new_pipeline()
//         .with_service_name(app_service_name)
//         .with_collector_endpoint(addr)
//         .install_batch(opentelemetry_sdk::runtime::Tokio)
//         .map_err(|e| {
//             println!("failed to install zipkin tracer: {:?}", e);
//             e.into()
//         })
// }

// Create a Resource that captures information about the entity for which telemetry is recorded.
fn resource(app_service_name: String) -> opentelemetry_sdk::Resource {
    opentelemetry_sdk::Resource::builder()
        .with_service_name(app_service_name)
        .with_attribute(KeyValue::new(SERVICE_VERSION, env!("CARGO_PKG_VERSION")))
        .with_attribute(KeyValue::new(
            DEPLOYMENT_ENVIRONMENT_NAME,
            env::var("DEPLOYMENT_ENVIRONMENT_NAME").unwrap_or_else(|_| "development".to_string()),
        ))
        .build()
}
async fn set_otlp_tracer_provider_from_env(app_service_name: String) -> Result<()> {
    let addr: Result<String> = env::var("OTLP_ADDR").context("otlp addr");
    let http_addr: Result<String> = env::var("OTLP_HTTP_ADDR").context("otlp http addr");
    let token: Option<String> = env::var("OTLP_AUTH_TOKEN").context("otlp addr").ok();
    // Basic Auth: base64(public_key:secret_key)
    let auth_header = token.map(|t| format!("Basic {t}"));
    match (addr, http_addr) {
        (Ok(addr), _) => {
            let mut metadata = tonic_types::metadata::MetadataMap::new();
            // let mut metadata = tonic::metadata::MetadataMap::new();
            if let Some(auth) = auth_header {
                metadata.insert("Authorization", auth.parse().unwrap());
            }

            let exporter = SpanExporter::builder()
                .with_tonic()
                .with_endpoint(&addr)
                .with_timeout(Duration::from_secs(10))
                .with_metadata(metadata)
                .build()?;

            let provider = SdkTracerProvider::builder()
                .with_resource(resource(app_service_name.clone()))
                // .with_sampler(opentelemetry_sdk::trace::Sampler::ParentBased(Box::new(
                //     opentelemetry_sdk::trace::Sampler::TraceIdRatioBased(1.0),
                // )))
                // .with_id_generator(opentelemetry_sdk::trace::RandomIdGenerator::default())
                .with_batch_exporter(exporter)
                // for test
                // .with_span_processor(
                //     BatchSpanProcessor::builder(exporter)
                //         .with_batch_config(
                //             opentelemetry_sdk::trace::BatchConfigBuilder::default()
                //                 .with_max_queue_size(5)
                //                 .with_max_export_batch_size(2)
                //                 .with_scheduled_delay(Duration::from_millis(100))
                //                 .build(),
                //         )
                //         .build(),
                // )
                .build();
            global::set_tracer_provider(provider.clone());
            GLOBAL_TRACER_PROVIDER.set(provider).ok();
            global::set_text_map_propagator(TraceContextPropagator::new());
            // Ok(Some(provider))
            Ok(())
        }
        (_, Ok(http_addr)) => {
            #[cfg(feature = "otlp-http")]
            {
                let mut headers = HashMap::new();
                if let Some(auth) = auth_header {
                    headers.insert("Authorization".to_string(), auth);
                }

                let exporter = SpanExporter::builder()
                    .with_http()
                    .with_endpoint(&http_addr)
                    .with_timeout(Duration::from_secs(10))
                    .with_headers(headers)
                    .build()?;

                let provider = SdkTracerProvider::builder()
                    .with_resource(resource(app_service_name.clone()))
                    // .with_sampler(opentelemetry_sdk::trace::Sampler::ParentBased(Box::new(
                    //     opentelemetry_sdk::trace::Sampler::TraceIdRatioBased(1.0),
                    // )))
                    // .with_id_generator(opentelemetry_sdk::trace::RandomIdGenerator::default())
                    .with_batch_exporter(exporter)
                    .build();

                global::set_tracer_provider(provider.clone());
                GLOBAL_TRACER_PROVIDER.set(provider).ok();
                global::set_text_map_propagator(TraceContextPropagator::new());
                // Ok(Some(provider))
                Ok(())
            }
            #[cfg(not(feature = "otlp-http"))]
            {
                return Err(anyhow::anyhow!(
                    "HTTP OTLP export not enabled. Compile with 'otlp-http' feature."
                ));
            }
        }
        (_, _) => {
            // not specified
            Ok(())
        }
    }
}

async fn create_otlp_logger_provider_layer_from_env(
    app_service_name: String,
) -> Option<OpenTelemetryTracingBridge<SdkLoggerProvider, opentelemetry_sdk::logs::SdkLogger>> {
    let addr: Result<String> = env::var("OTLP_ADDR").context("otlp addr");
    match addr {
        Ok(addr) => {
            // Get protocol configuration from environment or use default "none" (no log exporter)
            let protocol = env::var("OTLP_LOG_PROTOCOL").unwrap_or_else(|_| "none".to_string());
            let builder = LogExporter::builder();

            // Use specific log endpoint if provided, otherwise use the general OTLP address
            let log_endpoint = env::var("OTLP_LOG_ENDPOINT").unwrap_or_else(|_| addr.clone());

            // Try the specified protocol or auto-detect if set to "auto"
            let exporter = match protocol.as_str() {
                "grpc" => builder
                    .with_tonic()
                    .with_endpoint(&log_endpoint)
                    .with_timeout(Duration::from_secs(10))
                    .build(),
                "http" | "http/protobuf" => {
                    #[cfg(feature = "otlp-http")]
                    {
                        builder
                            .with_http()
                            .with_endpoint(&log_endpoint)
                            .with_timeout(Duration::from_secs(10))
                            .build()
                    }
                    #[cfg(not(feature = "otlp-http"))]
                    {
                        tracing::warn!(
                            "HTTP OTLP export not enabled. Compile with 'otlp-http' feature."
                        );
                        return None;
                    }
                }
                "auto" => {
                    // Try gRPC first, fall back to HTTP if it fails
                    let grpc_result = builder
                        .clone()
                        .with_tonic()
                        .with_endpoint(&log_endpoint)
                        .with_timeout(Duration::from_secs(10))
                        .build();
                    if grpc_result.is_err() {
                        tracing::debug!(
                            "gRPC log exporter failed, trying HTTP: {:?}",
                            grpc_result.err()
                        );
                        #[cfg(feature = "otlp-http")]
                        {
                            builder
                                .with_http()
                                .with_endpoint(&log_endpoint)
                                .with_timeout(Duration::from_secs(10))
                                .build()
                        }
                        #[cfg(not(feature = "otlp-http"))]
                        {
                            tracing::warn!(
                                "gRPC failed and HTTP OTLP export not enabled. Compile with 'otlp-http' feature for HTTP fallback."
                            );
                            return None;
                        }
                    } else {
                        grpc_result
                    }
                }
                // include "none"
                _ => {
                    tracing::warn!("OTLP log exporter is disabled.");
                    return None;
                }
            };
            match exporter {
                Ok(exp) => {
                    let provider = SdkLoggerProvider::builder()
                        .with_resource(resource(app_service_name.clone()))
                        .with_batch_exporter(exp)
                        .build();
                    let otel_layer = OpenTelemetryTracingBridge::new(&provider.clone());
                    GLOBAL_LOGGER_PROVIDER.set(provider).ok();
                    Some(otel_layer)
                }
                Err(e) => {
                    tracing::warn!(
                        "Failed to create OTLP log exporter: {:?}. Log telemetry will be disabled.",
                        e
                    );
                    None
                }
            }
        }
        Err(_) => {
            // OTLP address not specified
            None
        }
    }
}

async fn set_otlp_meter_provider_from_env(app_service_name: String) -> Result<()> {
    let exporter = MetricExporter::builder().with_tonic().build()?;

    let provider = SdkMeterProvider::builder()
        .with_periodic_exporter(exporter)
        .with_resource(resource(app_service_name.clone()))
        .build();
    global::set_meter_provider(provider.clone());
    GLOBAL_METER_PROVIDER.set(provider).ok();
    Ok(())
}

pub async fn setup_layer_from_logging_config(
    conf: &LoggingConfig,
) -> Result<Box<dyn Subscriber + Send + Sync + 'static>> {
    let lv = tracing::Level::from_str(conf.level.as_ref().unwrap_or(&"INFO".to_string()).as_str())
        .unwrap_or(tracing::Level::INFO);
    let filter = filter::Targets::new().with_default(lv);
    let env_filter = tracing_subscriber::EnvFilter::from_default_env();

    // as a deny filter (DEBUG, but remove noisy logs)
    let dir = conf
        .file_dir
        .as_ref()
        .map(|d| PathBuf::from_str(d).context("Invalid log file directory"))
        .unwrap_or(env::current_dir().map_err(|e| e.into()))?;

    let app_service_name = conf
        .app_name
        .clone()
        .unwrap_or_else(|| APP_SERVICE_NAME.to_string());

    set_otlp_meter_provider_from_env(app_service_name.clone()).await?;
    set_otlp_tracer_provider_from_env(app_service_name.clone()).await?;
    let otlp_layer = create_otlp_logger_provider_layer_from_env(app_service_name.clone()).await;
    let filter_otel = EnvFilter::new("info")
        .add_directive("hyper=off".parse().unwrap())
        .add_directive("h2=off".parse().unwrap());
    // .add_directive("tonic=off".parse().unwrap())
    // .add_directive("reqwest=off".parse().unwrap());
    let otlp_layer = otlp_layer.with_filter(filter_otel);

    // Creating the file empties the log of the last run, so nothing after it may fail.
    let log_file = conf
        .file_name
        .as_deref()
        .map(|file_name| {
            let path = dir.join(file_name);
            std::fs::create_dir_all(&dir)
                .and_then(|()| File::create(&path))
                .with_context(|| format!("cannot create the log file {path:?}"))
        })
        .transpose()?;
    let (json_file, text_file) = if conf.use_json {
        (log_file, None)
    } else {
        (None, log_file)
    };

    // let remote_tracer = zipkin_tracer_from_env(app_service_name.clone()).ok();
    let subscriber = Box::new(
        tracing_subscriber::registry()
            .with(filter)
            .with(env_filter)
            .with(otlp_layer)
            .with(json_file.map(|f| {
                Layer::new()
                    .with_writer(f.with_max_level(lv))
                    .with_ansi(false)
                    .json()
            }))
            .with(text_file.map(|f| {
                Layer::new()
                    .with_writer(f.with_max_level(lv))
                    .with_ansi(false)
            }))
            // .with(remote_tracer.map(|t| tracing_opentelemetry::layer().with_tracer(t)))
            .with(if !conf.use_json && conf.use_stdout {
                Some(tracing_subscriber::fmt::layer().pretty())
            } else {
                None
            })
            .with(if conf.use_json && conf.use_stdout {
                Some(tracing_subscriber::fmt::layer().json())
            } else {
                None
            }),
    );
    //
    // if conf.use_tokio_console {
    // subscriber = Box::new(subscriber.with(console_layer));
    // }
    Ok(subscriber)
}

// for simple stdout logging
pub fn tracing_init_test(level: tracing::Level) {
    let _ = tracing_subscriber::fmt().with_max_level(level).try_init();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    /// Set in the process that [`run_in_own_process`] starts.
    const OWN_PROCESS: &str = "COMMAND_UTILS_TEST_OWN_PROCESS";

    fn load<const N: usize>(variables: [(&str, &str); N]) -> LoggingConfig {
        LoggingConfigLoader::load(&EnvReader::from_iter(variables))
    }

    /// Runs a test of this module in a process of its own with these variables, and without the
    /// ones of the caller that would change its result. Changing those of this process would reach
    /// the tests that run beside it.
    fn run_in_own_process(test: &str, variables: &[(&str, &OsStr)]) {
        let output = std::process::Command::new(env::current_exe().unwrap())
            .args(["--exact", &format!("util::tracing::tests::{test}")])
            .env_remove("LOG_USE_JSON")
            .env_remove("LOG_USE_STDOUT")
            .env_remove("RUST_LOG")
            .env(OWN_PROCESS, "1")
            .envs(variables.iter().copied())
            .output()
            .unwrap();
        let shown = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{shown}");
        assert!(shown.contains("1 passed"), "{shown}");
    }

    #[test]
    fn every_log_setting_is_read() {
        assert_eq!(
            load([
                ("LOG_APP_NAME", "app"),
                ("LOG_LEVEL", "debug"),
                ("LOG_FILE_NAME", "app.log"),
                ("LOG_FILE_DIR", "/var/log/app"),
                ("LOG_USE_JSON", "true"),
                ("LOG_USE_STDOUT", "false"),
            ]),
            LoggingConfig {
                app_name: Some("app".to_string()),
                level: Some("DEBUG".to_string()),
                file_name: Some("app.log".to_string()),
                file_dir: Some("/var/log/app".to_string()),
                use_json: true,
                use_stdout: false,
            }
        );
    }

    #[test]
    fn a_log_setting_that_is_not_set_or_empty_is_the_default() {
        assert_eq!(load([]), LoggingConfig::new());
        assert_eq!(
            load([
                ("LOG_APP_NAME", ""),
                ("LOG_LEVEL", ""),
                ("LOG_FILE_NAME", ""),
                ("LOG_FILE_DIR", ""),
                ("LOG_USE_JSON", ""),
                ("LOG_USE_STDOUT", ""),
            ]),
            LoggingConfig::new()
        );
    }

    #[test]
    fn one_log_setting_takes_effect_without_the_others() {
        assert_eq!(
            load([("LOG_LEVEL", "warn")]),
            LoggingConfig {
                level: Some("WARN".to_string()),
                ..LoggingConfig::new()
            }
        );
        assert_eq!(
            load([("LOG_USE_JSON", "1")]),
            LoggingConfig {
                use_json: true,
                ..LoggingConfig::new()
            }
        );
    }

    #[test]
    fn only_the_log_setting_that_cannot_be_read_is_the_default() {
        assert_eq!(
            load([
                ("LOG_LEVEL", "loud"),
                ("LOG_FILE_DIR", "logs"),
                ("LOG_USE_JSON", "yes"),
                ("LOG_USE_STDOUT", "no"),
            ]),
            LoggingConfig {
                file_dir: Some("logs".to_string()),
                ..LoggingConfig::new()
            }
        );
    }

    #[tokio::test]
    async fn the_log_file_is_json_or_text() {
        if env::var_os(OWN_PROCESS).is_some() {
            write_a_log_file_in_each_format().await;
        } else {
            // The filter also reads RUST_LOG, which could leave the event out.
            run_in_own_process(
                "the_log_file_is_json_or_text",
                &[("RUST_LOG", OsStr::new("error"))],
            );
        }
    }

    async fn write_a_log_file_in_each_format() {
        for use_json in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let subscriber = setup_layer_from_logging_config(&LoggingConfig {
                file_name: Some("app.log".to_string()),
                file_dir: Some(dir.path().to_string_lossy().into_owned()),
                use_json,
                use_stdout: false,
                ..LoggingConfig::new()
            })
            .await
            .unwrap();
            tracing::subscriber::with_default(subscriber, || tracing::error!("written"));
            let log = std::fs::read_to_string(dir.path().join("app.log")).unwrap();
            assert_eq!(log.lines().count(), 1, "{log}");
            assert!(log.contains("written"), "{log}");
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&log).is_ok(),
                use_json,
                "{log}"
            );
        }
    }

    #[tokio::test]
    async fn a_log_file_that_cannot_be_created_is_an_error() {
        let executable = env::current_exe().unwrap();
        for (dir, name) in [
            // Below a file there is no directory, and a directory is no file.
            (executable.join("logs"), "app.log"),
            (executable.parent().unwrap().to_path_buf(), "."),
        ] {
            let error = setup_layer_from_logging_config(&LoggingConfig {
                file_name: Some(name.to_string()),
                file_dir: Some(dir.to_string_lossy().into_owned()),
                ..LoggingConfig::new()
            })
            .await
            .err()
            .unwrap();
            assert!(
                format!("{error:#}").contains(&*dir.to_string_lossy()),
                "{error:#}"
            );
        }
    }

    #[tokio::test]
    async fn a_log_file_is_kept_when_the_exporter_cannot_be_built() {
        if env::var_os(OWN_PROCESS).is_some() {
            fail_to_build_the_exporter_beside_a_log_file().await;
        } else {
            run_in_own_process(
                "a_log_file_is_kept_when_the_exporter_cannot_be_built",
                &[("OTLP_ADDR", OsStr::new("not an address"))],
            );
        }
    }

    async fn fail_to_build_the_exporter_beside_a_log_file() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("app.log");
        std::fs::write(&log, "of the last run").unwrap();
        let result = setup_layer_from_logging_config(&LoggingConfig {
            file_name: Some("app.log".to_string()),
            file_dir: Some(dir.path().to_string_lossy().into_owned()),
            ..LoggingConfig::new()
        })
        .await;
        assert!(result.is_err());
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "of the last run");
    }

    #[cfg(unix)]
    #[test]
    fn a_variable_of_no_concern_need_not_be_utf8() {
        use std::os::unix::ffi::OsStrExt;

        if env::var_os(OWN_PROCESS).is_some() {
            assert_eq!(
                load_tracing_config_from_env().unwrap().level.as_deref(),
                Some("DEBUG")
            );
        } else {
            run_in_own_process(
                "a_variable_of_no_concern_need_not_be_utf8",
                &[
                    ("COMMAND_UTILS_TEST_NOT_UTF8", OsStr::from_bytes(b"\xff")),
                    ("LOG_LEVEL", OsStr::new("debug")),
                ],
            );
        }
    }
}
