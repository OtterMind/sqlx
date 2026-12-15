use crate::{
    components::{platform, Components},
    drivers, output, settings,
    storage::Datasource,
};
use anyhow::{bail, Context, Result};
use sqlx_protocol::{Action, Connection, Database, Event, Request, VERSION};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio_util::sync::CancellationToken;

pub struct PreparedExecution {
    binary: PathBuf,
    args: Vec<String>,
    request: Request,
}

/// Wire-compatible engines reuse the native workers.
pub fn native_worker(kind: Database) -> Option<&'static str> {
    match kind {
        Database::Mysql
        | Database::Mariadb
        | Database::Tidb
        | Database::Greatsql
        | Database::Oceanbase
        | Database::Starrocks
        | Database::Doris => Some("mysql"),
        Database::Postgresql | Database::Cockroachdb | Database::Yugabytedb => Some("postgres"),
        Database::Redis => Some("redis"),
        Database::Mongodb => Some("mongodb"),
        Database::Sqlite => Some("sqlite"),
        Database::Duckdb => Some("duckdb"),
        _ => None,
    }
}
/// One engine's JDBC driver: the release component, its jar names, the driver class and whether
/// SQLX may ship it at all.
pub struct JdbcDriver {
    pub component: &'static str,
    pub jars: &'static [&'static str],
    /// Driver class the worker loads, and the entry a user-provided jar must carry.
    pub class: &'static str,
    /// A bundled driver arrives with the release; the rest must be provided by the user.
    pub bundled: bool,
}

/// Whether the engine runs through the JDBC worker at all.
pub fn uses_jdbc_driver(kind: Database) -> bool {
    native_worker(kind).is_none()
}
pub fn jdbc_driver(kind: Database) -> Result<JdbcDriver> {
    let driver = |component, jars, class| JdbcDriver {
        component,
        jars,
        class,
        bundled: true,
    };
    Ok(match kind {
        Database::Oracle => driver("oracle", &["ojdbc.jar"], "oracle.jdbc.OracleDriver"),
        Database::Sqlserver => driver(
            "sqlserver",
            &["mssql-jdbc.jar"],
            "com.microsoft.sqlserver.jdbc.SQLServerDriver",
        ),
        Database::Clickhouse => driver(
            "clickhouse",
            &["clickhouse-jdbc.jar", "slf4j-api.jar", "slf4j-nop.jar"],
            "com.clickhouse.jdbc.ClickHouseDriver",
        ),
        Database::Trino => driver("trino", &["trino-jdbc.jar"], "io.trino.jdbc.TrinoDriver"),
        Database::Opengauss => driver("opengauss", &["opengauss-jdbc.jar"], "org.opengauss.Driver"),
        Database::Dameng => driver("dameng", &["dm-jdbc.jar"], "dm.jdbc.driver.DmDriver"),
        Database::Kingbase => driver("kingbase", &["kingbase8-jdbc.jar"], "com.kingbase8.Driver"),
        Database::Tdengine => driver(
            "tdengine",
            &["taos-jdbcdriver.jar", "slf4j-nop.jar"],
            "com.taosdata.jdbc.ws.WebSocketDriver",
        ),
        Database::H2 => driver("h2", &["h2.jar"], "org.h2.Driver"),
        Database::Presto => driver(
            "presto",
            &["presto-jdbc.jar"],
            "com.facebook.presto.jdbc.PrestoDriver",
        ),
        Database::Hive => driver(
            "hive",
            &["hive-jdbc.jar", "slf4j-nop.jar"],
            "org.apache.hive.jdbc.HiveDriver",
        ),
        // Kylin's driver uses JAXB, which the JDK dropped in Java 11, and an slf4j 1.7 binding.
        Database::Kylin => driver(
            "kylin",
            &[
                "kylin-jdbc.jar",
                "jakarta.xml.bind-api.jar",
                "jaxb-runtime.jar",
                "istack-commons-runtime.jar",
                "jakarta.activation-api.jar",
                "txw2.jar",
                "slf4j-nop.jar",
            ],
            "org.apache.kylin.jdbc.Driver",
        ),
        Database::Xugu => driver("xugu", &["xugu-jdbc.jar"], "com.xugu.cloudjdbc.Driver"),
        // The vendors below do not allow redistribution, so SQLX publishes no driver for them and
        // the user drops the vendor jar into `sqlx driver add`.
        Database::Db2 => provided("db2", &["db2-jcc.jar"], "com.ibm.db2.jcc.DB2Driver"),
        Database::Informix => provided(
            "informix",
            &["informix-jdbc.jar"],
            "com.informix.jdbc.IfxDriver",
        ),
        Database::Sundb => provided(
            "sundb",
            &["goldilocks8.jar"],
            "sunje.goldilocks.jdbc.GoldilocksDriver",
        ),
        Database::Gbase8s => provided(
            "gbase8s",
            &["gbasedbt-jdbc.jar"],
            "com.gbasedbt.jdbc.IfxDriver",
        ),
        other => bail!("{other:?} is not a JDBC database"),
    })
}
/// A driver the release does not carry, because its vendor does not allow redistribution.
fn provided(
    component: &'static str,
    jars: &'static [&'static str],
    class: &'static str,
) -> JdbcDriver {
    JdbcDriver {
        component,
        jars,
        class,
        bundled: false,
    }
}
pub fn prepare(
    root: PathBuf,
    manifest: String,
    local: Option<PathBuf>,
    source: Datasource,
    action: Action,
    statements: Vec<String>,
) -> Result<PreparedExecution> {
    let kind = source.connection.database_type;
    let mut request = Request {
        protocol_version: VERSION,
        action,
        connection: source.connection,
        statements,
        driver_jars: vec![],
        driver_class: String::new(),
    };
    let mut args = Vec::new();
    let native = native_worker(kind);
    let binary = if let Some(dir) = local {
        if let Some(name) = native {
            dir.join(format!(
                "sqlx-driver-{name}{}",
                std::env::consts::EXE_SUFFIX
            ))
        } else {
            let driver = jdbc_driver(kind)?;
            args.extend([
                "-jar".to_owned(),
                dir.join("sqlx-jdbc.jar").to_string_lossy().into_owned(),
            ]);
            // A driver installed with `sqlx driver add` is loaded here too, so a development run and a
            // release run use the same classpath.
            let mut jars = drivers::provided(&root, driver.component)?;
            for jar in driver.jars {
                let path = dir
                    .join(jar)
                    .canonicalize()
                    .with_context(|| format!("development JDBC driver {jar} is missing"))?;
                if jars
                    .iter()
                    .any(|provided| provided.file_name() == path.file_name())
                {
                    continue;
                }
                jars.push(path);
            }
            if jars.is_empty() {
                bail!("no JDBC driver is available for {}", kind.name());
            }
            for jar in jars {
                request
                    .driver_jars
                    .push(jar.canonicalize()?.to_string_lossy().into_owned());
            }
            PathBuf::from(std::env::var_os("SQLX_JAVA_BIN").unwrap_or_else(|| "java".into()))
        }
    } else {
        let manager = Components::new(root, manifest);
        let platform = platform()?;
        if let Some(name) = native {
            let m = manager.manifest(false)?;
            manager.ensure(name, &platform, manager.asset(&m, name, &platform)?)?
        } else {
            let driver = jdbc_driver(kind)?;
            // A driver the user provides is resolved before anything is downloaded: an engine whose
            // vendor allows no redistribution must not fetch a JRE only to report that the driver is
            // missing.
            let provided = drivers::provided(&manager.root, driver.component)?;
            if provided.is_empty() && !driver.bundled {
                bail!(
                    "SQLX does not redistribute the {} driver; run `sqlx driver add --type {} --jar <path>` with the vendor driver jar first",
                    driver.component,
                    kind.name()
                );
            }
            let m = manager.manifest(false)?;
            let java = manager.ensure("java", &platform, manager.asset(&m, "java", &platform)?)?;
            let runner = manager.ensure("jdbc", "any", manager.asset(&m, "jdbc", "any")?)?;
            args.extend(["-jar".into(), runner.to_string_lossy().into_owned()]);
            // A provided jar is loaded before the released one it replaces, and the rest of the
            // component keeps supplying what the driver needs, such as a logging API or JAXB. An
            // engine the release does not carry loads only what the user provided.
            let mut jars = provided;
            if driver.bundled {
                let entry = manager.ensure(
                    driver.component,
                    "any",
                    manager.asset(&m, driver.component, "any")?,
                )?;
                let directory = entry.parent().context("JDBC component has no directory")?;
                let mut released: Vec<PathBuf> = fs::read_dir(directory)?
                    .filter_map(|item| item.ok().map(|item| item.path()))
                    .filter(|path| path.extension().is_some_and(|extension| extension == "jar"))
                    .filter(|path| !jars.iter().any(|jar| jar.file_name() == path.file_name()))
                    .collect();
                released.sort();
                jars.extend(released);
                if jars.is_empty() {
                    bail!("JDBC component {} contains no jar", driver.component);
                }
            }
            for jar in jars {
                request
                    .driver_jars
                    .push(jar.canonicalize()?.to_string_lossy().into_owned());
            }
            java
        }
    };
    request.driver_class = match native {
        Some(_) => String::new(),
        None => jdbc_driver(kind)?.class.to_owned(),
    };
    Ok(PreparedExecution {
        binary,
        args,
        request,
    })
}

/// Some drivers only report a closed connection when the server does not serve TLS.
/// Point at the documented fix when nothing was executed and TLS verification is on.
fn connection_failure_hint(
    connection: &Connection,
    index: Option<usize>,
    outcome: &str,
) -> Option<&'static str> {
    (index.is_none() && outcome == "not_started" && connection.tls == "verify-full")
        .then_some("the connection failed before any statement; if this database does not serve TLS, retry with --tls disable")
}
/// Resolve the settings one execution uses, so every command stores and previews the same way.
pub fn output_settings(
    root: &Path,
    mode: output::Mode,
    preview: Option<u64>,
    result_mode: Option<settings::ResultMode>,
) -> Result<(Output, settings::Effective)> {
    let settings = settings::Settings::load(root)?;
    let effective = settings::resolve(root, &settings, preview, result_mode)?;
    let out = Output {
        mode,
        full: effective.result_mode == settings::ResultMode::Full,
        preview_rows: effective.preview_rows,
        results_dir: effective.results_dir.clone(),
        results_owned: matches!(effective.results_dir_source, settings::Source::Default),
    };
    Ok((out, effective))
}
/// Remove expired stored results; called once per execution.
pub fn prune_results(effective: &settings::Effective) -> Result<()> {
    crate::results::prune(
        &effective.results_dir,
        crate::results::CLI_ORIGIN,
        effective.retention,
        crate::results::MAX_STORED_BYTES,
    )?;
    Ok(())
}
/// How one execution prints its result.
pub struct Output {
    pub mode: output::Mode,
    /// Print every row instead of a preview, and store nothing.
    pub full: bool,
    pub preview_rows: u64,
    pub results_dir: PathBuf,
    /// Whether the result directory is the private default rather than a configured one.
    pub results_owned: bool,
}
pub fn run(
    root: PathBuf,
    manifest: String,
    local: Option<PathBuf>,
    source: Datasource,
    action: Action,
    statements: Vec<String>,
    out: Output,
) -> Result<bool> {
    run_to(
        io::stdout().lock(),
        root,
        manifest,
        local,
        source,
        action,
        statements,
        out,
        Observer::new(),
    )
}
/// Hooks a caller attaches to one execution.
pub struct Observer<'a> {
    /// Cancels the running execution when it is triggered; Ctrl-C triggers it as well.
    pub cancel: CancellationToken,
    /// Called once per worker event, before the event reaches the result writer.
    pub event: Option<&'a mut dyn FnMut(&Event)>,
}
impl Observer<'_> {
    /// An execution that only Ctrl-C can stop and that nothing observes.
    pub fn new() -> Self {
        Self {
            cancel: CancellationToken::new(),
            event: None,
        }
    }
}
impl Default for Observer<'_> {
    fn default() -> Self {
        Self::new()
    }
}

/// Run an execution and write its result to `output`.
///
/// The CLI passes stdout; the MCP server passes a buffer so protocol output stays clean. Both
/// modes always leave exactly one valid JSON object behind, including when the worker cannot be
/// started or stops in the middle of a result.
#[allow(clippy::too_many_arguments)]
pub fn run_to<W: Write>(
    output: W,
    root: PathBuf,
    manifest: String,
    local: Option<PathBuf>,
    source: Datasource,
    action: Action,
    statements: Vec<String>,
    out: Output,
    observer: Observer<'_>,
) -> Result<bool> {
    let connection = source.connection.clone();
    let writer_options = output::writer_options(
        out.mode,
        out.full,
        out.preview_rows,
        &source.id,
        &source.name,
        statements.clone(),
        &out.results_dir,
        out.results_owned,
        &root,
    );
    let prepared = prepare(root, manifest, local, source, action, statements)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let Observer { cancel, mut event } = observer;
    runtime.block_on(async move {
        let signal = cancel.clone();
        let signal_task = tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            signal.cancel();
        });
        let mut writer = output::Writer::new(output, writer_options);
        let result = prepared
            .execute(
                |worker_event| {
                    if let Some(observer) = event.as_deref_mut() {
                        observer(&worker_event);
                    }
                    writer.event(worker_event)
                },
                cancel,
            )
            .await;
        signal_task.abort();
        let success = match result {
            Ok(success) => {
                writer.finish(success)?;
                success
            }
            Err(error) => {
                // The worker never started or the connection to it broke: report it inside the
                // printed object instead of leaving a half-written one behind.
                writer.failure(
                    "sqlx.error",
                    &sqlx_protocol::redact(&format!("{error:#}"), &connection),
                )?;
                false
            }
        };
        Ok(success)
    })
}

impl PreparedExecution {
    pub async fn execute<F>(self, mut emit: F, cancel: CancellationToken) -> Result<bool>
    where
        F: FnMut(Event) -> Result<()>,
    {
        let Self {
            binary,
            args,
            request,
        } = self;
        let mut command = tokio::process::Command::new(&binary);
        #[cfg(windows)]
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW
        let mut child = command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("cannot start database worker")?;
        let mut input = child.stdin.take().unwrap();
        let encoded = serde_json::to_vec(&request)?;
        let input_task = tokio::spawn(async move {
            input.write_all(&encoded).await?;
            input.shutdown().await
        });
        let mut errors = child.stderr.take().unwrap();
        let error_task = tokio::spawn(async move {
            let mut tail = Vec::new();
            let mut buffer = [0; 1024];
            while let Ok(n) = errors.read(&mut buffer).await {
                if n == 0 {
                    break;
                }
                tail.extend_from_slice(&buffer[..n]);
                if tail.len() > 8192 {
                    tail.drain(..tail.len() - 8192);
                }
            }
            tail
        });
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut ready = false;
        let mut connected = false;
        let mut complete = None;
        let mut failed = false;
        let mut next = 0_usize;
        let mut active = None;
        let mut active_result: Option<(usize, usize, u64)> = None;
        let mut next_result = 0;
        let mut stream_error = None;
        loop {
            let line = tokio::select! {
                result=lines.next_line()=>result,
                _=cancel.cancelled()=> {stream_error=Some("execution interrupted; an in-flight write may have completed".to_string());break;}
            };
            let line = match line {
                Ok(Some(line)) => line,
                Ok(None) => break,
                Err(e) => {
                    stream_error = Some(e.to_string());
                    break;
                }
            };
            let mut event: Event = match serde_json::from_str(&line) {
                Ok(e) => e,
                Err(_) => {
                    // A driver may print to the stream the worker owns -- Kylin's Avatica client does
                    // -- and that line is not part of the protocol. Report it where diagnostics go and
                    // keep reading: the events that matter are still well formed, and a missing
                    // completion stays an error below.
                    eprintln!(
                        "sqlx: ignoring unexpected worker output: {}",
                        sqlx_protocol::redact(&line, &request.connection)
                    );
                    continue;
                }
            };
            let validation: Result<()> = (|| {
                if complete.is_some() {
                    bail!("worker emitted data after completion");
                }
                if !ready && !matches!(event, Event::Ready { .. }) {
                    bail!("worker handshake missing");
                }
                match &mut event {
                    Event::Ready { protocol_version } => {
                        if ready || *protocol_version != VERSION {
                            bail!("incompatible worker handshake");
                        }
                        ready = true;
                    }
                    Event::Connected => {
                        if connected {
                            bail!("duplicate connection event");
                        }
                        connected = true;
                    }
                    Event::StatementStart { index } => {
                        if !connected
                            || active.is_some()
                            || *index != next
                            || *index >= request.statements.len()
                            || failed
                        {
                            bail!("invalid statement sequence");
                        }
                        active = Some(*index);
                        next_result = 0;
                    }
                    Event::Columns {
                        index,
                        result,
                        columns,
                    } => {
                        if active != Some(*index)
                            || active_result.is_some()
                            || *result != next_result
                        {
                            bail!("result does not belong to active statement");
                        }
                        active_result = Some((*result, columns.len(), 0));
                    }
                    Event::Row {
                        index,
                        result,
                        values,
                    } => {
                        let (result_id, width, rows) = active_result
                            .as_mut()
                            .context("row arrived without column metadata")?;
                        if active != Some(*index) || *result_id != *result || *width != values.len()
                        {
                            bail!("invalid result row");
                        }
                        *rows += 1;
                    }
                    Event::ResultEnd {
                        index,
                        result,
                        rows,
                        ..
                    } => {
                        let (result_id, _, received) =
                            active_result.context("result ended without metadata")?;
                        if active != Some(*index)
                            || result_id != *result
                            || rows.parse::<u64>()? != received
                        {
                            bail!("incomplete result stream");
                        }
                        active_result = None;
                        next_result += 1;
                    }
                    Event::StatementEnd { index } => {
                        if active != Some(*index) || active_result.is_some() {
                            bail!("invalid statement completion");
                        }
                        active = None;
                        next += 1;
                    }
                    Event::Skipped { index } => {
                        if !failed || *index != next {
                            bail!("invalid skipped statement sequence");
                        }
                        next += 1;
                    }
                    Event::Error {
                        index,
                        message,
                        outcome,
                        ..
                    } => {
                        failed = true;
                        if let Some(i) = index {
                            if active == Some(*i) {
                                active = None;
                                active_result = None;
                                next = *i + 1;
                            } else if *i >= request.statements.len() {
                                bail!("invalid error statement index");
                            }
                        }
                        *message = sqlx_protocol::redact(message, &request.connection);
                        if let Some(hint) =
                            connection_failure_hint(&request.connection, *index, outcome)
                        {
                            message.push_str(&format!(" ({hint})"));
                        }
                    }
                    Event::Complete { success } => {
                        if *success
                            && (!connected
                                || failed
                                || active.is_some()
                                || next != request.statements.len())
                        {
                            bail!("worker claimed success before all statements completed");
                        }
                        complete = Some(*success);
                    }
                }
                Ok(())
            })();
            if let Err(e) = validation {
                stream_error = Some(e.to_string());
                break;
            }
            emit(event)?;
        }
        if stream_error.is_some() {
            let _ = child.kill().await;
        }
        let status = child.wait().await?;
        let stdin_result = input_task.await?;
        let stderr = error_task.await?;
        let success = stream_error.is_none()
            && complete == Some(true)
            && status.success()
            && stdin_result.is_ok();
        if !success && (stream_error.is_some() || complete.is_none() || complete == Some(true)) {
            let message = stream_error
                .unwrap_or_else(|| "worker exited without a valid successful completion".into());
            emit(Event::Error {
                index: active,
                code: "worker.incomplete".into(),
                message,
                outcome: if active.is_some() {
                    "unknown"
                } else {
                    "incomplete"
                }
                .into(),
            })?;
        }
        if !stderr.is_empty() {
            eprintln!(
                "{}",
                sqlx_protocol::redact(&String::from_utf8_lossy(&stderr), &request.connection)
            );
        }
        Ok(success)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn connection(tls: &str) -> Connection {
        Connection {
            database_type: Database::Oracle,
            host: "127.0.0.1".into(),
            port: 1521,
            database: String::new(),
            service: "FREEPDB1".into(),
            username: String::new(),
            password: String::new(),
            tls: tls.into(),
            properties: std::collections::BTreeMap::new(),
        }
    }
    #[test]
    fn hints_at_tls_disable_only_before_any_statement() {
        let verified = connection("verify-full");
        assert!(connection_failure_hint(&verified, None, "not_started").is_some());
        // A statement that already ran must not suggest changing the transport.
        assert!(connection_failure_hint(&verified, Some(0), "failed").is_none());
        assert!(connection_failure_hint(&verified, None, "unknown").is_none());
        assert!(connection_failure_hint(&connection("disable"), None, "not_started").is_none());
    }
}
