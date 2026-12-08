//! 连接生命周期模块
//! 连接建立/断开、状态查询、心跳、事务的开始/提交/回滚。

use super::driver::{AnyPool, DriverKind};
use super::manager::{ConnectionManager, ManagedConnection};
use super::types::*;
use anyhow::{anyhow, Context, Result};
use sqlx::mysql::{MySqlConnectOptions, MySqlPoolOptions, MySqlSslMode};
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions, PgSslMode};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex, Notify};
use tokio::time::interval;

/// 同一连接 ID 的建连、断开与 SQLite 文件替换串行化。
///
/// 连接表的读锁不能跨 `pool.close().await` 持有；仅先 remove 又会留下
/// “替换途中另一个 connect 插入同 ID”的竞态，因此用独立的生命周期锁兜底。
fn lifecycle_lock(connection_id: &str) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<std::sync::Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();
    let locks = LOCKS.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let mut guards = locks
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guards
        .entry(connection_id.to_string())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

static SQLITE_TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

fn sqlite_sibling_path(database: &Path, label: &str) -> PathBuf {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = SQLITE_TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = database
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "database.sqlite".to_string());
    database.with_file_name(format!(
        ".{file_name}.{label}.{}.{timestamp}.{seq}",
        std::process::id()
    ))
}

fn sqlite_sidecar_path(main_path: &Path, suffix: &str) -> PathBuf {
    let mut os_string = main_path.as_os_str().to_os_string();
    os_string.push(suffix);
    PathBuf::from(os_string)
}

fn remove_file_quietly(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => tracing::warn!("清理 SQLite 临时文件失败 {}：{}", path.display(), error),
    }
}

fn sync_file(path: &Path) -> Result<()> {
    File::open(path)
        .with_context(|| format!("打开 SQLite 临时文件进行 fsync 失败：{}", path.display()))?
        .sync_all()
        .with_context(|| format!("fsync SQLite 临时文件失败：{}", path.display()))
}

fn sync_directory(path: &Path) {
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        match File::open(parent).and_then(|dir| dir.sync_all()) {
            Ok(()) => {}
            Err(error) => tracing::debug!(
                "fsync SQLite 目录失败（不影响已完成的替换） {}：{}",
                parent.display(),
                error
            ),
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// 以只读方式打开候选备份，执行 `PRAGMA integrity_check`，再用 `VACUUM INTO`
/// 生成独立、完整的临时副本。
///
/// 直接 `fs::copy` 一个处于 WAL 模式的在线库可能漏掉尚未检查点的内容；
/// `VACUUM INTO` 由 SQLite 读取已提交视图，源库带 WAL 也能得到一致副本。
async fn prepare_sqlite_restore_copy(source: &Path, destination: &Path) -> Result<()> {
    if !source.is_file() {
        return Err(anyhow!("SQLite 备份文件不存在：{}", source.display()));
    }
    let mut header = [0_u8; 16];
    File::open(source)
        .with_context(|| format!("读取 SQLite 备份文件失败：{}", source.display()))?
        .read_exact(&mut header)
        .map_err(|error| anyhow!("备份文件过小或无法读取，不是完整的 SQLite 数据库：{error}"))?;
    if &header != b"SQLite format 3\0" {
        return Err(anyhow!(
            "备份文件不是合法的 SQLite 数据库（文件头不匹配）：{}",
            source.display()
        ));
    }

    let options = SqliteConnectOptions::new()
        .filename(source)
        .read_only(true)
        .create_if_missing(false)
        .busy_timeout(Duration::from_secs(30));
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .map_err(|error| anyhow!("无法打开备份文件（不是合法 SQLite 数据库）：{error}"))?;

    let result = async {
        let integrity_rows = sqlx::query_scalar::<_, String>("PRAGMA integrity_check")
            .fetch_all(&pool)
            .await
            .context("执行备份库 integrity_check 失败")?;
        if integrity_rows.len() != 1 || integrity_rows[0] != "ok" {
            let detail = integrity_rows.join("；");
            return Err(anyhow!("备份文件未通过 SQLite 完整性检查：{detail}"));
        }

        let destination_sql = destination.to_string_lossy();
        sqlx::query("VACUUM INTO ?")
            .bind(destination_sql.as_ref())
            .execute(&pool)
            .await
            .context("生成 SQLite 还原临时副本失败")?;
        Ok::<(), anyhow::Error>(())
    }
    .await;
    pool.close().await;
    result?;

    sync_file(destination)?;

    // 复制/整理后的文件也必须重新验证，避免磁盘写入异常或源 WAL 遗漏。
    validate_sqlite_database(destination).await?;
    Ok(())
}

async fn validate_sqlite_database(path: &Path) -> Result<()> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .create_if_missing(false)
        .busy_timeout(Duration::from_secs(30));
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .map_err(|error| anyhow!("无法打开 SQLite 数据库 {}：{error}", path.display()))?;
    let result = sqlx::query_scalar::<_, String>("PRAGMA integrity_check")
        .fetch_all(&pool)
        .await;
    pool.close().await;

    let rows = result.context("执行 SQLite integrity_check 失败")?;
    if rows.len() == 1 && rows[0] == "ok" {
        Ok(())
    } else {
        Err(anyhow!(
            "SQLite 完整性检查未通过 {}：{}",
            path.display(),
            rows.join("；")
        ))
    }
}

fn copy_file_permissions(source: &Path, destination: &Path) {
    match std::fs::metadata(source)
        .and_then(|metadata| std::fs::set_permissions(destination, metadata.permissions()))
    {
        Ok(()) => {}
        Err(error) => tracing::warn!(
            "沿用原 SQLite 文件权限失败 {} -> {}：{}",
            source.display(),
            destination.display(),
            error
        ),
    }
}

const SQLITE_FILE_SUFFIXES: [&str; 4] = ["", "-wal", "-shm", "-journal"];

/// 将主库及其 WAL/SHM 一起改名；已成功移动的项通过 `moved_old` 记录，供失败回滚。
fn move_sqlite_files(
    main_path: &Path,
    destination_main: &Path,
    moved: &mut Vec<(PathBuf, PathBuf)>,
) -> Vec<anyhow::Error> {
    let mut errors = Vec::new();
    for suffix in SQLITE_FILE_SUFFIXES {
        let from = sqlite_sidecar_path(main_path, suffix);
        if !from.exists() {
            continue;
        }
        let to = sqlite_sidecar_path(destination_main, suffix);
        match std::fs::rename(&from, &to) {
            Ok(()) => moved.push((from, to)),
            Err(error) => errors.push(anyhow!(
                "移动 {} -> {} 失败：{error}",
                from.display(),
                to.display()
            )),
        }
    }
    errors
}

/// 逆序把已移动的旧文件改回原位置；每一项都独立尝试，避免首个失败阻断其余回滚。
fn restore_sqlite_files(moved: &[(PathBuf, PathBuf)]) -> Vec<anyhow::Error> {
    let mut errors = Vec::new();
    for (original, backup) in moved.iter().rev() {
        match std::fs::rename(backup, original) {
            Ok(()) => {}
            Err(error) => errors.push(anyhow!(
                "恢复 {} -> {} 失败：{error}",
                backup.display(),
                original.display()
            )),
        }
    }
    errors
}

fn summarize_errors(errors: &[anyhow::Error]) -> String {
    errors
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("；")
}

/// 把配置里的 SSL 模式映射为 MySQL 驱动的枚举
fn to_mysql_ssl_mode(mode: SslMode) -> MySqlSslMode {
    match mode {
        SslMode::Disabled => MySqlSslMode::Disabled,
        SslMode::Preferred => MySqlSslMode::Preferred,
        SslMode::Required => MySqlSslMode::Required,
        SslMode::VerifyCa => MySqlSslMode::VerifyCa,
        SslMode::VerifyIdentity => MySqlSslMode::VerifyIdentity,
    }
}

/// 把配置里的 SSL 模式映射为 PostgreSQL 驱动的枚举
///
/// PG 没有独立的「验证身份」档位，最严格一档 VerifyFull 同时校验证书链与主机名。
fn to_pg_ssl_mode(mode: SslMode) -> PgSslMode {
    match mode {
        SslMode::Disabled => PgSslMode::Disable,
        SslMode::Preferred => PgSslMode::Prefer,
        SslMode::Required => PgSslMode::Require,
        SslMode::VerifyCa => PgSslMode::VerifyCa,
        SslMode::VerifyIdentity => PgSslMode::VerifyFull,
    }
}

/// 前端未填写的路径会以空串传来，这里统一视为未配置
fn non_empty_path(path: &Option<String>) -> Option<&str> {
    path.as_deref().map(str::trim).filter(|p| !p.is_empty())
}

/// 判定错误是否为 TLS 握手阶段读到了明文数据
///
/// MySQL 服务端 TLS 协商失败时常用明文 ERR 包回应，rustls 会把它当成损坏的 TLS 记录，
/// 报 `received corrupt message of type UnknownProtocolVersion`，并被 sqlx 包成 `Io`。
fn is_tls_handshake_failure(err: &sqlx::Error) -> bool {
    let msg = match err {
        sqlx::Error::Io(e) => e.to_string(),
        other => other.to_string(),
    };
    msg.contains("corrupt message") || msg.contains("UnknownProtocolVersion")
}

/// 提前校验 TLS 文件，避免驱动只抛出底层的 “No such file or directory”
fn validate_ssl_files(ssl: &SslConfig) -> Result<()> {
    if ssl.mode == SslMode::Disabled {
        return Ok(());
    }

    let ca = non_empty_path(&ssl.ca_path);
    let cert = non_empty_path(&ssl.cert_path);
    let key = non_empty_path(&ssl.key_path);

    if cert.is_some() != key.is_some() {
        return Err(anyhow!("TLS 客户端证书与私钥必须同时配置"));
    }

    for (label, path) in [("CA 证书", ca), ("客户端证书", cert), ("客户端私钥", key)] {
        if let Some(path) = path {
            if !std::path::Path::new(path).is_file() {
                return Err(anyhow!("TLS {}文件不存在或不可读：{}", label, path));
            }
        }
    }

    Ok(())
}

/// 构造 PostgreSQL 连接参数
///
/// `database` 为 None 时沿用服务端默认库（PG 协议中空库名等同未指定）。
fn build_pg_options(
    config: &ConnectionConfig,
    host: &str,
    port: u16,
    database: Option<&str>,
) -> PgConnectOptions {
    let ssl = &config.ssl_config;
    let mut opts = PgConnectOptions::new()
        .host(host)
        .port(port)
        .username(&config.username)
        .password(&config.password)
        .ssl_mode(to_pg_ssl_mode(ssl.mode));

    // PG 的 CA 参数名为 root_cert
    if let Some(path) = non_empty_path(&ssl.ca_path) {
        opts = opts.ssl_root_cert(path);
    }
    if let Some(path) = non_empty_path(&ssl.cert_path) {
        opts = opts.ssl_client_cert(path);
    }
    if let Some(path) = non_empty_path(&ssl.key_path) {
        opts = opts.ssl_client_key(path);
    }
    if let Some(db) = database {
        opts = opts.database(db);
    }
    opts
}

impl ConnectionManager {
    /// 建立连接
    pub async fn connect(&self, request: ConnectionRequest) -> Result<String> {
        let id = request.config.id.clone();
        let lifecycle = lifecycle_lock(&id);
        let _lifecycle_guard = lifecycle.lock().await;
        self.connect_inner(request).await
    }

    /// 调用方必须持有 `lifecycle_lock(&request.config.id)`。
    async fn connect_inner(&self, request: ConnectionRequest) -> Result<String> {
        let id = request.config.id.clone();

        // 检查是否已存在
        {
            let connections = self.connections.read().await;
            if connections.contains_key(&id) {
                return Err(anyhow!("连接 {} 已存在", id));
            }
        }

        validate_ssl_files(&request.config.ssl_config)?;

        // 启用 SSH 时先建隧道，数据库实际连本地转发端口；
        // request.config.host/port 作为 SSH 服务器侧的目标地址。
        // 隧道对象在此处持有，若后续建池失败会随作用域 Drop 一并关闭。
        let (tunnel, host, port) = match &request.ssh_config {
            Some(ssh) => {
                if request.config.driver == DriverKind::Sqlite {
                    return Err(anyhow!("SQLite 本地文件连接不支持 SSH 隧道"));
                }
                let factory = self
                    .tunnel_factory()
                    .ok_or_else(|| anyhow!("当前版本不包含 SSH 隧道功能"))?;
                let tunnel = factory(
                    ssh.clone(),
                    request.config.host.clone(),
                    request.config.port,
                )
                .await?;
                let local_port = tunnel.local_port();
                (Some(tunnel), "127.0.0.1".to_string(), local_port)
            }
            None => (None, request.config.host.clone(), request.config.port),
        };

        // 证书路径为空串时视为未配置，避免把空路径交给驱动
        let ssl = &request.config.ssl_config;

        // 远程/SSH 连接场景下，首次建连 RTT 高，预热更多空闲连接 + 放宽等待，减少用户感知
        let is_remote = request.ssh_config.is_some()
            || !matches!(
                request.config.host.as_str(),
                "localhost" | "127.0.0.1" | "::1"
            );
        let mut pool_config = request.config.pool_config.clone();
        if is_remote {
            pool_config.min_connections = pool_config.min_connections.max(5);
            pool_config.connect_timeout = pool_config.connect_timeout.max(15);
        }

        let mut tls_disabled = false;

        // 按驱动创建连接池
        let pool = match request.config.driver {
            DriverKind::MySql => {
                let mode = ssl.mode;
                let connect = |ssl_mode: MySqlSslMode| {
                    let mut opts = MySqlConnectOptions::new()
                        .host(&host)
                        .port(port)
                        .username(&request.config.username)
                        .password(&request.config.password)
                        .ssl_mode(ssl_mode);

                    if let Some(path) = non_empty_path(&ssl.ca_path) {
                        opts = opts.ssl_ca(path);
                    }
                    if let Some(path) = non_empty_path(&ssl.cert_path) {
                        opts = opts.ssl_client_cert(path);
                    }
                    if let Some(path) = non_empty_path(&ssl.key_path) {
                        opts = opts.ssl_client_key(path);
                    }
                    if let Some(db) = &request.config.database {
                        opts = opts.database(db);
                    }

                    async move {
                        MySqlPoolOptions::new()
                            .max_connections(pool_config.max_connections)
                            .min_connections(pool_config.min_connections)
                            .acquire_timeout(Duration::from_secs(pool_config.connect_timeout))
                            .idle_timeout(Duration::from_secs(pool_config.idle_timeout))
                            .max_lifetime(Duration::from_secs(pool_config.max_lifetime))
                            .connect_with(opts)
                            .await
                    }
                };

                match connect(to_mysql_ssl_mode(mode)).await {
                    Ok(pool) => AnyPool::MySql(pool),
                    // 「首选」的语义是能加密就加密：服务端 TLS 协商失败时退回明文重连一次，
                    // 必需/校验类模式不满足条件，仍然硬失败。
                    Err(e) if mode == SslMode::Preferred && is_tls_handshake_failure(&e) => {
                        tracing::warn!("TLS 握手失败，按「首选」语义回退为明文连接：{}", e);
                        tls_disabled = true;
                        connect(MySqlSslMode::Disabled).await.map(AnyPool::MySql)?
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            DriverKind::Postgres => {
                // PG 的 db 名与 MySQL 的库等价，连接时直接指定；切换 schema 走 search_path。
                // 用户未填库时（空串）交给服务端决定，避免连到名为空串的库
                let database = request
                    .config
                    .database
                    .as_deref()
                    .map(str::trim)
                    .filter(|db| !db.is_empty());
                let opts = build_pg_options(&request.config, &host, port, database);

                PgPoolOptions::new()
                    .max_connections(pool_config.max_connections)
                    .min_connections(pool_config.min_connections)
                    .acquire_timeout(Duration::from_secs(pool_config.connect_timeout))
                    .idle_timeout(Duration::from_secs(pool_config.idle_timeout))
                    .max_lifetime(Duration::from_secs(pool_config.max_lifetime))
                    .connect_with(opts)
                    .await
                    .map(AnyPool::Postgres)?
            }
            DriverKind::Sqlite => {
                // database 字段承载本地文件路径；不允许为空，避免静默创建内存库/临时库
                let path = request
                    .config
                    .database
                    .as_deref()
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .ok_or_else(|| anyhow!("SQLite 连接必须指定数据库文件路径"))?;

                let mut opts: SqliteConnectOptions = format!("sqlite://{}", path)
                    .parse::<SqliteConnectOptions>()
                    .context("SQLite 数据库文件路径无效")?
                    // 文件不存在时直接报错，而不是静默创建一个空库让用户误以为连上了
                    .create_if_missing(false)
                    .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
                    .synchronous(sqlx::sqlite::SqliteSynchronous::Normal)
                    .foreign_keys(true)
                    // 写并发靠 busy_timeout 排队（WAL 下多读一写）；
                    // 取 max(connect_timeout, 5s)，避免 connect_timeout 过小时写入立刻报 SQLITE_BUSY
                    .busy_timeout(Duration::from_secs(pool_config.connect_timeout.max(5)));

                // TLS 配置对本地文件无意义，忽略即可（不报错，保持表单可复用）
                if request.config.ssl_config.mode != SslMode::Disabled {
                    tracing::debug!("SQLite 连接忽略 SSL 配置（本地文件不使用 TLS）");
                }
                let _ = &mut opts;

                SqlitePoolOptions::new()
                    // 强制单连接：SQLite 每个连接持有独立的 schema cache，
                    // 池内轮换连接执行 DDL（如 schema diff 的 DROP+RENAME+CREATE 序列）
                    // 时，落在"缓存陈旧"连接上的语句会误报
                    // "already exists" / "there is already another table or index"。
                    // 桌面客户端对本地文件的查询本就微秒级，串行化无感知。
                    .max_connections(1)
                    // SQLite 常驻连接无收益，且每个连接独立打开文件句柄
                    .min_connections(0)
                    .acquire_timeout(Duration::from_secs(pool_config.connect_timeout))
                    .idle_timeout(Duration::from_secs(pool_config.idle_timeout))
                    .max_lifetime(Duration::from_secs(pool_config.max_lifetime))
                    .connect_with(opts)
                    .await
                    .map_err(|e| anyhow!("打开 SQLite 数据库失败：{}", e))
                    .map(AnyPool::Sqlite)?
            }
        };

        // 测试连接；失败时显式关池，避免半建立的池仍持有 SQLite 文件句柄。
        if let Err(error) = pool.ping().await {
            pool.close().await;
            return Err(error.into());
        }

        // 回查实际落地的数据库名：配置未填库时 PG 由服务端决定（默认与用户名同名），
        // 前端在连接节点上标注该值，避免把 schema 误当成数据库；
        // SQLite 的「库」就是文件路径本身，直接采用配置值
        let current_database = match &pool {
            AnyPool::Postgres(pg) => sqlx::query_scalar::<_, String>("SELECT current_database()")
                .fetch_one(pg)
                .await
                .ok(),
            AnyPool::MySql(mysql) => sqlx::query_scalar::<_, Option<String>>("SELECT DATABASE()")
                .fetch_one(mysql)
                .await
                .ok()
                .flatten(),
            AnyPool::Sqlite(_) => request.config.database.clone(),
        };

        // 启动心跳
        let heartbeat_handle = self.spawn_heartbeat(
            id.clone(),
            pool.clone(),
            request.config.pool_config.heartbeat_interval,
        );

        // 保存连接
        let mut managed = ManagedConnection {
            config: request.config,
            pool: Some(pool),
            current_database,
            state: ConnectionState::Connected,
            connected_at: Some(Instant::now()),
            last_error: None,
            heartbeat_handle: Some(heartbeat_handle),
            transaction: Arc::new(Mutex::new(None)),
            query_cancel: Arc::new(AtomicBool::new(false)),
            query_notify: Arc::new(Notify::new()),
            query_running: Arc::new(AtomicBool::new(false)),
            session: Arc::new(Mutex::new(None)),
            pg_session: Arc::new(Mutex::new(None)),
            metadata_cache: Arc::new(Mutex::new(HashMap::new())),
            tunnel,
            tls_disabled,
        };

        // 建池期间可能有同 id 的并发 connect 先完成插入（TOCTOU），必须在写锁内复查：
        // 重复时停止本连接的心跳、丢弃隧道，并在锁外关闭连接池，
        // 避免持锁关闭阻塞其他连接，同时保证池/心跳/隧道都不泄漏。
        {
            let mut connections = self.connections.write().await;
            if connections.contains_key(&id) {
                if let Some(handle) = managed.heartbeat_handle.take() {
                    handle.abort();
                }
                let pool = managed.pool.take();
                managed.tunnel = None;
                drop(connections);
                if let Some(pool) = pool {
                    pool.close().await;
                }
                return Err(anyhow!("连接 {} 已存在", id));
            }
            // 查询登记条目先于连接可见：挂接本连接的在途镜像标志，
            // 连接期间发起的查询通过同一登记条目共享代次与取消水位（H-04）
            super::executor::init_query_registration(&id, managed.query_running.clone());
            connections.insert(id.clone(), managed);
        }

        Ok(id)
    }

    /// 断开连接
    ///
    /// 连接表写锁只用于摘除条目，`pool.close().await` 与隧道关闭都放在锁外执行：
    /// 关池可能等待在途查询返回，持锁关闭会让其他连接的状态查询/执行全部阻塞。
    pub async fn disconnect(&self, connection_id: &str) -> Result<()> {
        let lifecycle = lifecycle_lock(connection_id);
        let _lifecycle_guard = lifecycle.lock().await;
        self.disconnect_inner(connection_id).await
    }

    /// 调用方必须持有该连接的生命周期锁。
    async fn disconnect_inner(&self, connection_id: &str) -> Result<()> {
        // 摘除查询登记条目，避免计数与代次跨连接串线
        //（在途票据仍持有条目的 Arc，结束时 Drop 安全递减）
        super::executor::reset_query_registration(connection_id);

        let removed = {
            let mut connections = self.connections.write().await;
            connections.remove(connection_id)
        };

        if let Some(mut conn) = removed {
            // 停止心跳
            if let Some(handle) = conn.heartbeat_handle.take() {
                handle.abort();
            }

            // 先丢弃事务（Drop 自动回滚），再关闭池，避免池关闭等待被事务占用的物理连接
            conn.transaction = Arc::new(Mutex::new(None));
            let session = conn.session.clone();
            let pg_session = conn.pg_session.clone();
            let pool = conn.pool.take();

            // 关闭 SSH 隧道：Drop 中终止本地监听任务并释放 SSH 会话
            conn.tunnel = None;

            conn.state = ConnectionState::Disconnected;
            drop(conn);

            // 释放持久会话连接（归还池后随池关闭一并销毁）
            session.lock().await.take();
            pg_session.lock().await.take();

            if let Some(pool) = pool {
                pool.close().await;
            }
        }

        // 关闭该连接按需建立的按库附加池
        let extra_pools: Vec<PgPool> = {
            let mut pools = self.pg_pools.lock().await;
            let keys: Vec<(String, String)> = pools
                .keys()
                .filter(|(id, _)| id == connection_id)
                .cloned()
                .collect();
            keys.into_iter().filter_map(|k| pools.remove(&k)).collect()
        };
        for pool in extra_pools {
            pool.close().await;
        }

        Ok(())
    }

    /// 用经过完整性校验的 SQLite 文件替换当前连接的数据库并重新建连。
    ///
    /// 调用期间会暂时摘除连接并关闭连接池，因此调用方应先提示用户停止查询/提交事务。
    /// 旧主库会保留为同目录唯一的 `.bak...` 文件；旧 WAL/SHM 在重连成功后清理。
    /// 任一步骤失败都会尝试恢复旧文件；重连失败同样返回 Err，绝不表示还原成功。
    pub async fn replace_sqlite_database(
        &self,
        connection_id: &str,
        source_path: &Path,
    ) -> Result<()> {
        let lifecycle = lifecycle_lock(connection_id);
        let _lifecycle_guard = lifecycle.lock().await;

        let config = {
            let connections = self.connections.read().await;
            let conn = connections
                .get(connection_id)
                .ok_or_else(|| anyhow!("连接 {} 不存在或已断开", connection_id))?;
            if conn.config.driver != DriverKind::Sqlite {
                return Err(anyhow!("仅 SQLite 连接支持整库文件还原"));
            }
            conn.config.clone()
        };
        let target_path = config
            .database
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| anyhow!("SQLite 连接未配置数据库文件路径"))?;
        if !target_path.is_file() {
            return Err(anyhow!(
                "当前 SQLite 数据库文件不存在：{}",
                target_path.display()
            ));
        }

        // 先在连接池之外验证并整理源文件，非法备份不会影响当前连接。
        let staged_path = sqlite_sibling_path(&target_path, "restore-new");
        remove_file_quietly(&staged_path);
        if let Err(error) = prepare_sqlite_restore_copy(source_path, &staged_path).await {
            remove_file_quietly(&staged_path);
            return Err(error);
        }
        copy_file_permissions(&target_path, &staged_path);

        // 通知在途查询取消：按代次推进取消水位并唤醒执行方（H-04）。
        // 真正的物理连接由 pool.close() 等待归还后关闭；
        // 连接表条目已先摘除，避免关闭期间新查询继续拿到旧池。
        let had_running_query = super::executor::cancel_connection_queries(connection_id);
        if had_running_query {
            tracing::warn!("SQLite 还原前检测到在途查询，已请求取消：{connection_id}");
        }

        if let Err(error) = self.disconnect_inner(connection_id).await {
            remove_file_quietly(&staged_path);
            return Err(error.context("断开 SQLite 连接失败，未替换数据库"));
        }

        let backup_base = sqlite_sibling_path(&target_path, "bak");
        let mut moved_old = Vec::new();
        let move_errors = move_sqlite_files(&target_path, &backup_base, &mut moved_old);
        if !move_errors.is_empty() {
            let rollback_errors = restore_sqlite_files(&moved_old);
            remove_file_quietly(&staged_path);
            if !rollback_errors.is_empty() {
                return Err(anyhow!(
                    "移走旧 SQLite 文件失败：{}；旧文件回滚不完整，为避免混用 WAL/SHM 未重连：{}",
                    summarize_errors(&move_errors),
                    summarize_errors(&rollback_errors)
                ));
            }
            let reconnect_error = self
                .connect_inner(ConnectionRequest {
                    config,
                    ssh_config: None,
                })
                .await
                .err()
                .map(|error| format!("；恢复后重连失败：{error}"))
                .unwrap_or_default();
            return Err(anyhow!(
                "移走旧 SQLite 文件失败：{}；旧文件已恢复{reconnect_error}",
                summarize_errors(&move_errors)
            ));
        }

        if let Err(install_error) = std::fs::rename(&staged_path, &target_path) {
            let rollback_errors = restore_sqlite_files(&moved_old);
            remove_file_quietly(&staged_path);
            if !rollback_errors.is_empty() {
                return Err(anyhow!(
                    "安装还原数据库失败：{install_error}；旧文件回滚不完整，\
                     为避免混用 WAL/SHM 未重连：{}",
                    summarize_errors(&rollback_errors)
                ));
            }
            let reconnect_error = self
                .connect_inner(ConnectionRequest {
                    config,
                    ssh_config: None,
                })
                .await
                .err()
                .map(|error| format!("；恢复后重连失败：{error}"))
                .unwrap_or_default();
            return Err(anyhow!(
                "安装还原数据库失败：{install_error}；旧文件已恢复{reconnect_error}"
            ));
        }
        sync_directory(&target_path);

        // 新库已经就位。只有用原配置成功重连后才能提交替换；否则删除新库及其
        // 可能产生的 WAL/SHM，再把旧文件改名回来，避免新旧 WAL 混用。
        if let Err(reconnect_error) = self
            .connect_inner(ConnectionRequest {
                config: config.clone(),
                ssh_config: None,
            })
            .await
        {
            let mut cleanup_errors = Vec::new();
            for suffix in SQLITE_FILE_SUFFIXES {
                let path = sqlite_sidecar_path(&target_path, suffix);
                match std::fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => cleanup_errors.push(anyhow!(
                        "清理失败的新库文件 {} 失败：{error}",
                        path.display()
                    )),
                }
            }
            let rollback_errors = if cleanup_errors.is_empty() {
                restore_sqlite_files(&moved_old)
            } else {
                tracing::error!("新库文件未清理干净，跳过旧库恢复与自动重连，避免 WAL/SHM 混用");
                Vec::new()
            };
            if !cleanup_errors.is_empty() || !rollback_errors.is_empty() {
                return Err(anyhow!(
                    "SQLite 还原后重连失败：{reconnect_error}；自动回滚不完整，\
                     为避免 WAL/SHM 混用已保持断开。新库清理错误：{}；旧库恢复错误：{}；\
                     旧库备份：{}",
                    summarize_errors(&cleanup_errors),
                    summarize_errors(&rollback_errors),
                    backup_base.display()
                ));
            }
            let old_reconnect_error = self
                .connect_inner(ConnectionRequest {
                    config,
                    ssh_config: None,
                })
                .await
                .err()
                .map(|error| format!("；旧库重连也失败：{error}"))
                .unwrap_or_default();
            return Err(anyhow!(
                "SQLite 还原后重连失败：{reconnect_error}；新库已移除、旧库已恢复\
                 {old_reconnect_error}"
            ));
        }

        // 重连成功后旧 WAL/SHM 已无用途；保留旧主库作为恢复点。
        for (original, backup) in &moved_old {
            if original != &target_path {
                remove_file_quietly(backup);
            }
        }
        tracing::info!(
            "SQLite 整库还原完成（连接 {}）：{}；旧主库保留在 {}",
            connection_id,
            target_path.display(),
            backup_base.display()
        );
        Ok(())
    }

    /// 获取连接状态
    pub async fn get_status(&self, connection_id: &str) -> Result<ConnectionStatus> {
        let connections = self.connections.read().await;

        let conn = connections
            .get(connection_id)
            .ok_or_else(|| anyhow!("连接不存在: {}", connection_id))?;

        Ok(ConnectionStatus {
            id: connection_id.to_string(),
            driver: conn.config.driver,
            database: conn.current_database.clone(),
            state: state_key(&conn.state).to_string(),
            message: state_message(&conn.state),
            connected_at: conn.connected_at.map(|t| format!("{:?}", t)),
            last_error: conn.last_error.clone(),
            stability_score: 100,
            health_status: if matches!(conn.state, ConnectionState::Connected) {
                "good"
            } else {
                "poor"
            }
            .to_string(),
        })
    }

    /// 连接的驱动类型
    /// 查询连接驱动类型；前端据此决定可用功能（如 Excel 导出走 MySQL/PG 两套行转换）。
    pub async fn driver_of(&self, connection_id: &str) -> Result<DriverKind> {
        let connections = self.connections.read().await;
        connections
            .get(connection_id)
            .map(|conn| conn.config.driver)
            .ok_or_else(|| anyhow!("连接不存在: {}", connection_id))
    }

    /// PG 主池（连接时指定的库；未指定时为服务端默认库）与实际落地的库名
    pub(super) async fn pg_main_pool(
        &self,
        connection_id: &str,
    ) -> Result<(PgPool, Option<String>)> {
        let connections = self.connections.read().await;
        let conn = connections
            .get(connection_id)
            .ok_or_else(|| anyhow!("连接不存在: {}", connection_id))?;
        let pool = conn
            .pool
            .as_ref()
            .ok_or_else(|| anyhow!("连接不可用: {}", connection_id))?;
        match pool {
            AnyPool::Postgres(pg) => Ok((pg.clone(), conn.current_database.clone())),
            AnyPool::MySql(_) | AnyPool::Sqlite(_) => {
                Err(anyhow!("连接 {} 不是 PostgreSQL 连接", connection_id))
            }
        }
    }

    /// 取指定数据库的 PG 池
    ///
    /// PG 的数据库无法在同一连接内切换：与主库相同时复用主池，否则按需建立附加池并缓存，
    /// 断开连接时统一关闭。SSH 隧道场景下附加池同样连本地转发端口。
    pub(super) async fn pg_pool_for(&self, connection_id: &str, database: &str) -> Result<PgPool> {
        let (main_pool, current_database, config, host, port) = {
            let connections = self.connections.read().await;
            let conn = connections
                .get(connection_id)
                .ok_or_else(|| anyhow!("连接不存在: {}", connection_id))?;
            let pool = conn
                .pool
                .as_ref()
                .ok_or_else(|| anyhow!("连接不可用: {}", connection_id))?;
            let main_pool = match pool {
                AnyPool::Postgres(pg) => pg.clone(),
                AnyPool::MySql(_) | AnyPool::Sqlite(_) => {
                    return Err(anyhow!("连接 {} 不是 PostgreSQL 连接", connection_id))
                }
            };
            // 隧道存在时数据库只监听在本地转发端口
            let (host, port) = match &conn.tunnel {
                Some(tunnel) => ("127.0.0.1".to_string(), tunnel.local_port()),
                None => (conn.config.host.clone(), conn.config.port),
            };
            (
                main_pool,
                conn.current_database.clone(),
                conn.config.clone(),
                host,
                port,
            )
        };

        if current_database.as_deref() == Some(database) {
            return Ok(main_pool);
        }

        let key = (connection_id.to_string(), database.to_string());
        if let Some(pool) = self.pg_pools.lock().await.get(&key) {
            return Ok(pool.clone());
        }

        // 附加池只为浏览数据/查询元数据服务，连接数按小池配置即可
        let opts = build_pg_options(&config, &host, port, Some(database));
        let pool = PgPoolOptions::new()
            .max_connections(2)
            .min_connections(0)
            .acquire_timeout(Duration::from_secs(config.pool_config.connect_timeout))
            .idle_timeout(Duration::from_secs(config.pool_config.idle_timeout))
            .max_lifetime(Duration::from_secs(config.pool_config.max_lifetime))
            .connect_with(opts)
            .await
            .map_err(|e| anyhow!("连接数据库 {} 失败：{}", database, e))?;

        // 并发下可能已有同库的池，保留先插入者，关闭后建的
        let mut pools = self.pg_pools.lock().await;
        let existing = pools.get(&key).cloned();
        match existing {
            Some(existing) => {
                drop(pools);
                pool.close().await;
                Ok(existing)
            }
            None => {
                pools.insert(key, pool.clone());
                Ok(pool)
            }
        }
    }

    /// 启动心跳
    fn spawn_heartbeat(
        &self,
        connection_id: String,
        pool: AnyPool,
        interval_secs: u64,
    ) -> tokio::task::JoinHandle<()> {
        let connections = self.connections.clone();
        // 防止心跳间隔为 0 导致 interval panic
        let interval_secs = interval_secs.max(1);

        tokio::spawn(async move {
            let mut ticker = interval(Duration::from_secs(interval_secs));
            // 单次心跳失败可能只是瞬时网络抖动，连续多次失败才判定连接失效
            const MAX_CONSECUTIVE_FAILURES: u32 = 3;
            let mut consecutive_failures: u32 = 0;

            loop {
                ticker.tick().await;

                // 执行心跳检测
                let result = pool.ping().await;

                // 查询执行期间会长时间持有读锁；这里用 try_write 避免排队写锁阻塞后续读请求
                let mut connections = match connections.try_write() {
                    Ok(guard) => guard,
                    Err(_) => {
                        tracing::debug!("Heartbeat state update skipped for {}", connection_id);
                        continue;
                    }
                };
                if let Some(conn) = connections.get_mut(&connection_id) {
                    match result {
                        Ok(()) => {
                            consecutive_failures = 0;
                            conn.state = ConnectionState::Connected;
                            conn.last_error = None;
                        }
                        Err(e) => {
                            consecutive_failures += 1;
                            tracing::warn!(
                                "Heartbeat failed for connection {} ({}/{}): {}",
                                connection_id,
                                consecutive_failures,
                                MAX_CONSECUTIVE_FAILURES,
                                e
                            );
                            if consecutive_failures >= MAX_CONSECUTIVE_FAILURES {
                                let message =
                                    format!("心跳连续失败 {} 次：{}", consecutive_failures, e);
                                conn.last_error = Some(message.clone());
                                conn.state = ConnectionState::Failed(message);
                            } else {
                                conn.last_error = Some(format!("心跳失败：{}", e));
                                conn.state = ConnectionState::Reconnecting {
                                    attempt: consecutive_failures,
                                };
                            }
                        }
                    }
                }
            }
        })
    }

    /// 开始事务：从池中钉扎一条物理连接，COMMIT/ROLLBACK 前所有语句都在该连接上执行
    pub async fn begin_transaction(&self, connection_id: &str) -> Result<()> {
        let connections = self.connections.read().await;
        let conn = connections
            .get(connection_id)
            .ok_or_else(|| anyhow!("连接不存在: {}", connection_id))?;

        let pool = conn.pool.as_ref().ok_or_else(|| anyhow!("连接尚未建立"))?;

        let mut txn_guard = conn.transaction.lock().await;
        if txn_guard.is_some() {
            return Err(anyhow!("事务已在进行中，请先提交或回滚"));
        }
        // BEGIN 也走与查询一致的取消/超时保护（审查遗留 R1-3）：等待池连接挂死时
        // 可被取消请求中断、受 MAX_QUERY_DURATION 约束（H-08 纯 DML 迁移的 BEGIN
        // 挂起即受此保护）；中断时事务尚未登记，无副作用。
        let txn = super::executor::run_transaction_step(connection_id, pool.begin(), false)
            .await
            .context("开始事务失败")?;
        *txn_guard = Some(txn);

        Ok(())
    }

    /// 提交事务
    pub async fn commit_transaction(&self, connection_id: &str) -> Result<()> {
        let connections = self.connections.read().await;
        let conn = connections
            .get(connection_id)
            .ok_or_else(|| anyhow!("连接不存在: {}", connection_id))?;

        let mut txn_guard = conn.transaction.lock().await;
        // 先 take 清理事务槽再执行（审查遗留 R1-3）：COMMIT 被取消/超时中断时
        // 事务随 future 丢弃（sqlx Drop 自动回滚）、连接协议流破坏由 sqlx 关闭，
        // 绝不复用半提交状态；中断并登记丢弃代次，cancel_query 据此回报前端。
        let txn = txn_guard
            .take()
            .ok_or_else(|| anyhow!("没有正在进行的事务"))?;
        super::executor::run_transaction_step(connection_id, async { txn.commit().await }, true)
            .await
            .context("提交事务失败")?;

        Ok(())
    }

    /// 回滚事务
    pub async fn rollback_transaction(&self, connection_id: &str) -> Result<()> {
        let connections = self.connections.read().await;
        let conn = connections
            .get(connection_id)
            .ok_or_else(|| anyhow!("连接不存在: {}", connection_id))?;

        let mut txn_guard = conn.transaction.lock().await;
        // 先 take 清理事务槽再执行（审查遗留 R1-3）：ROLLBACK 被取消/超时中断时
        // 与 COMMIT 同——事务随 future 丢弃、连接关闭，绝不复用半提交状态。
        let txn = txn_guard
            .take()
            .ok_or_else(|| anyhow!("没有正在进行的事务"))?;
        super::executor::run_transaction_step(connection_id, async { txn.rollback().await }, true)
            .await
            .context("回滚事务失败")?;

        Ok(())
    }
}

/// `ConnectionStatus.state` 的取值：前端按它做分支判断（InfoPanel / ConnectionTree），
/// 必须是稳定的小写单词，不能直接格式化枚举的 Debug 输出。
fn state_key(state: &ConnectionState) -> &'static str {
    match state {
        ConnectionState::Disconnected => "disconnected",
        ConnectionState::Connecting => "connecting",
        ConnectionState::Connected => "connected",
        ConnectionState::Reconnecting { .. } => "reconnecting",
        ConnectionState::Failed(_) => "failed",
    }
}

/// `ConnectionStatus.message` 的展示文案；`Failed` 透传底层错误信息。
fn state_message(state: &ConnectionState) -> String {
    match state {
        ConnectionState::Connected => "Connected".to_string(),
        ConnectionState::Connecting => "Connecting...".to_string(),
        ConnectionState::Reconnecting { attempt } => {
            format!("Reconnecting (attempt {})", attempt)
        }
        ConnectionState::Failed(msg) => msg.clone(),
        ConnectionState::Disconnected => "Disconnected".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::SqlitePool;

    // 测试模块内 `super` 是 session 自身，connection 层的兄弟模块需上溯两层
    use super::super::executor::reset_query_registration;

    fn ssl(mode: SslMode, ca: Option<&str>, cert: Option<&str>, key: Option<&str>) -> SslConfig {
        SslConfig {
            mode,
            ca_path: ca.map(str::to_string),
            cert_path: cert.map(str::to_string),
            key_path: key.map(str::to_string),
        }
    }

    #[test]
    fn test_validate_ssl_files() {
        let missing = "/tmp/auroradb-not-exists-ca.pem";

        // 路径不存在时给出明确提示
        let err = validate_ssl_files(&ssl(SslMode::VerifyCa, Some(missing), None, None))
            .expect_err("缺少 CA 文件应报错");
        assert!(err.to_string().contains("CA 证书文件不存在"), "{err}");

        // disabled 时忽略遗留路径，不阻断连接
        assert!(validate_ssl_files(&ssl(SslMode::Disabled, Some(missing), None, None)).is_ok());

        // 证书与私钥必须成对出现
        let err = validate_ssl_files(&ssl(SslMode::VerifyCa, None, Some(missing), None))
            .expect_err("只配置证书应报错");
        assert!(err.to_string().contains("必须同时配置"), "{err}");

        // 文件存在时通过
        let dir = std::env::temp_dir().join("auroradb-ssl-validate-test");
        std::fs::create_dir_all(&dir).unwrap();
        let ca = dir.join("ca.pem");
        std::fs::write(&ca, b"dummy").unwrap();
        let ca_str = ca.to_str().unwrap().to_string();
        assert!(validate_ssl_files(&ssl(SslMode::VerifyCa, Some(&ca_str), None, None)).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_detect_tls_handshake_failure() {
        let corrupt = sqlx::Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "received corrupt message of type UnknownProtocolVersion",
        ));
        assert!(is_tls_handshake_failure(&corrupt));

        // 普通网络错误不应触发明文回退
        let refused = sqlx::Error::Io(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            "Connection refused",
        ));
        assert!(!is_tls_handshake_failure(&refused));
    }

    #[test]
    fn test_status_state_keys_are_stable_words() {
        // 前端（InfoPanel / ConnectionTree）按 state 做分支，取值变更需同步前端映射
        assert_eq!(state_key(&ConnectionState::Disconnected), "disconnected");
        assert_eq!(state_key(&ConnectionState::Connecting), "connecting");
        assert_eq!(state_key(&ConnectionState::Connected), "connected");
        assert_eq!(
            state_key(&ConnectionState::Reconnecting { attempt: 3 }),
            "reconnecting"
        );
        assert_eq!(state_key(&ConnectionState::Failed("x".into())), "failed");
    }

    #[test]
    fn test_status_message() {
        assert_eq!(state_message(&ConnectionState::Connected), "Connected");
        assert_eq!(state_message(&ConnectionState::Connecting), "Connecting...");
        assert_eq!(
            state_message(&ConnectionState::Reconnecting { attempt: 2 }),
            "Reconnecting (attempt 2)"
        );
        assert_eq!(
            state_message(&ConnectionState::Disconnected),
            "Disconnected"
        );

        // Failed 透传底层错误原文（已由 error.rs 统一中文化），不能二次翻译丢失细节
        let failed = ConnectionState::Failed("认证失败（MySQL 1045：Access denied）".into());
        assert_eq!(
            state_message(&failed),
            "认证失败（MySQL 1045：Access denied）"
        );
    }

    // -------------------------------------------------------------------------
    // 审查遗留 R1-3：手动事务 API（begin/commit/rollback_transaction）的取消/超时
    // 保护——语句统一经 run_transaction_step（run_query 代次判定 + MAX_QUERY_DURATION）。
    // 用 SQLite 内存池做端到端回归，不依赖外部数据库。
    // -------------------------------------------------------------------------

    /// 构造带 SQLite 内存池的连接条目，供手动事务 API 端到端单测；返回具体池句柄
    /// 便于测试占用连接。
    async fn sqlite_memory_connection(
        manager: &ConnectionManager,
        id: &str,
        max_connections: u32,
    ) -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(max_connections)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let managed = ManagedConnection {
            config: ConnectionConfig {
                id: id.to_string(),
                name: id.to_string(),
                driver: DriverKind::Sqlite,
                host: String::new(),
                port: 0,
                database: Some(":memory:".to_string()),
                username: String::new(),
                password: String::new(),
                pool_config: PoolConfig::default(),
                ssl_config: SslConfig::default(),
                safety_mode: SafetyMode::Off,
            },
            pool: Some(AnyPool::Sqlite(pool.clone())),
            current_database: None,
            state: ConnectionState::Connected,
            connected_at: Some(Instant::now()),
            last_error: None,
            heartbeat_handle: None,
            transaction: Arc::new(Mutex::new(None)),
            query_cancel: Arc::new(AtomicBool::new(false)),
            query_notify: Arc::new(Notify::new()),
            query_running: Arc::new(AtomicBool::new(false)),
            session: Arc::new(Mutex::new(None)),
            pg_session: Arc::new(Mutex::new(None)),
            metadata_cache: Arc::new(Mutex::new(HashMap::new())),
            tunnel: None,
            tls_disabled: false,
        };
        manager
            .connections
            .write()
            .await
            .insert(id.to_string(), managed);
        reset_query_registration(id);
        pool
    }

    /// 手动事务 API 正常路径回归：begin/commit/rollback 均已接入查询级的代次登记
    /// 与超时保护（run_transaction_step），重复 BEGIN 与无事务收尾的报错约定不变。
    #[tokio::test]
    async fn manual_transaction_round_trip_uses_query_protection() {
        let id = format!("r13-manual-txn-{}", std::process::id());
        let manager = ConnectionManager::new();
        let _pool = sqlite_memory_connection(&manager, &id, 2).await;

        manager.begin_transaction(&id).await.unwrap();
        assert!(
            manager
                .begin_transaction(&id)
                .await
                .unwrap_err()
                .to_string()
                .contains("已在进行中"),
            "重复 BEGIN 报错约定不变"
        );
        manager.commit_transaction(&id).await.unwrap();
        manager.begin_transaction(&id).await.unwrap();
        manager.rollback_transaction(&id).await.unwrap();
        assert!(
            manager
                .commit_transaction(&id)
                .await
                .unwrap_err()
                .to_string()
                .contains("没有正在进行的事务"),
            "无事务 COMMIT 报错约定不变"
        );
        assert!(
            manager
                .rollback_transaction(&id)
                .await
                .unwrap_err()
                .to_string()
                .contains("没有正在进行的事务"),
            "无事务 ROLLBACK 报错约定不变"
        );

        reset_query_registration(&id);
    }

    /// R1-3 核心场景：等待池连接的 BEGIN 可被取消。占住 max=1 的内存池唯一连接，
    /// BEGIN 只能在 acquire 上挂起；旧实现无取消保护会一直挂死（H-08 纯 DML 迁移
    /// 即受此影响），现在 cancel_query 应能中断它，且事务槽不残留、连接可复用。
    #[tokio::test]
    async fn begin_transaction_is_cancellable_while_waiting_for_pool_connection() {
        let id = format!("r13-begin-cancel-{}", std::process::id());
        let manager = Arc::new(ConnectionManager::new());
        let pool = sqlite_memory_connection(&manager, &id, 1).await;
        // 占住唯一物理连接，BEGIN 只能等待取连接（此等待阶段可被取消/超时保护）
        let _held = pool.acquire().await.unwrap();

        let handle = {
            let manager = manager.clone();
            let id = id.clone();
            tokio::spawn(async move { manager.begin_transaction(&id).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;

        // BEGIN 已登记查询票据（在途计数 1），取消按代次生效；BEGIN 尚未登记
        // 会话事务，取消不回报事务回滚
        assert!(!manager.cancel_query(&id).await.unwrap());
        let err = handle.await.unwrap().unwrap_err();
        assert!(
            format!("{err:#}").contains("取消"),
            "挂起的 BEGIN 应被取消中断: {err:#}"
        );

        // 被取消的 BEGIN 无副作用：事务槽不残留，连接可正常开启下一个事务
        assert!(
            manager
                .connections
                .read()
                .await
                .get(&id)
                .unwrap()
                .transaction
                .lock()
                .await
                .is_none(),
            "被取消的 BEGIN 不得残留事务槽"
        );
        drop(_held);
        manager.begin_transaction(&id).await.unwrap();
        manager.rollback_transaction(&id).await.unwrap();

        reset_query_registration(&id);
    }
}
