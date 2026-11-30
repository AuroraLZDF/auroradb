//! 连接管理器核心类型定义
//! 仅持有连接注册表与连接状态的类型定义；各方法实现拆分到 session/executor/metadata 兄弟模块。

use super::driver::{AnyPool, AnyTransaction};
use super::tunnel::{Tunnel, TunnelFactory};
use super::types::*;
use anyhow::{anyhow, Result};
use sqlx::pool::PoolConnection;
use sqlx::{MySql, MySqlPool, PgPool, Postgres};
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{Mutex, Notify, RwLock};

/// 连接管理器
pub struct ConnectionManager {
    pub(super) connections: Arc<RwLock<HashMap<String, ManagedConnection>>>,
    /// PG 按库附加的连接池：key 为 (连接 ID, 数据库名)
    ///
    /// PG 的数据库在建立连接时固定、无法在同一连接内切换，浏览非默认库只能另开连接池；
    /// 按需建立并缓存，断开连接时统一关闭。
    pub(super) pg_pools: Arc<Mutex<HashMap<(String, String), PgPool>>>,
    /// SSH 隧道工厂：专业版启动时注入；免费版为 None，SSH 连接会明确报错。
    tunnel_factory: Option<TunnelFactory>,
}

/// 管理的连接
pub struct ManagedConnection {
    pub config: ConnectionConfig,
    pub pool: Option<AnyPool>,
    /// 建立连接后实际落在的数据库名：配置未填库时 PG 由服务端决定（默认与用户名同名），
    /// 前端据此在连接节点上标注当前库，避免把 schema 误认为数据库
    pub current_database: Option<String>,
    pub state: ConnectionState,
    pub connected_at: Option<Instant>,
    pub last_error: Option<String>,
    pub heartbeat_handle: Option<tokio::task::JoinHandle<()>>,
    /// 进行中事务：BEGIN 时钉扎一条物理连接，COMMIT/ROLLBACK 前所有语句都在该连接上执行
    pub transaction: Arc<Mutex<Option<AnyTransaction>>>,
    /// 查询取消信号：cancel_query 置位并唤醒，执行中的查询据此终止（配合 query_notify 双保险）
    pub query_cancel: Arc<AtomicBool>,
    pub query_notify: Arc<Notify>,
    /// 是否有查询正在执行：取消时据此判断是否真的需要丢弃事务（无在途查询时不丢用户事务）
    pub query_running: Arc<AtomicBool>,
    /// MySQL 持久会话连接：`USE` / `SET` 这类会话级语句必须与后续查询落在同一条物理连接上，
    /// 且不能随语句结束归还连接池（否则会话语义丢失并污染池中连接的默认库）。
    /// 懒创建：只有在用户执行过会话语句后才占用一条物理连接。
    pub session: Arc<Mutex<Option<PoolConnection<MySql>>>>,
    /// PostgreSQL 持久会话连接：`SET search_path` / `SET ...` 是会话级设置，
    /// 必须与后续查询落在同一条物理连接上，不能随语句结束归还连接池。
    /// 懒创建：只有执行过（或即将执行可能带会话设置的）语句后才占用一条物理连接。
    pub pg_session: Arc<Mutex<Option<PoolConnection<Postgres>>>>,
    /// 元数据缓存：对象树/表结构带 TTL，避免每次展开都打 INFORMATION_SCHEMA
    pub(crate) metadata_cache: Arc<Mutex<HashMap<String, (Instant, MetadataCacheValue)>>>,
    /// SSH 隧道：连接期间必须存活，断开时置 None 触发 Drop 关闭
    pub tunnel: Option<Box<dyn Tunnel>>,
    /// 连接是否因 TLS 握手失败已回退为明文连接（仅 MySQL「首选」模式可能为 true）。
    /// 外部备份/还原 CLI 需要据此决定是否禁用 TLS，否则会与连接实际状态不一致。
    pub tls_disabled: bool,
}

impl ManagedConnection {
    /// 取 MySQL 池的克隆；仅供尚未迁移方言的模块使用，PG 连接返回带功能名的明确错误
    pub fn mysql_pool(&self, feature: &str) -> Result<MySqlPool> {
        let pool = self.pool.as_ref().ok_or_else(|| anyhow!("连接尚未建立"))?;
        Ok(pool.as_mysql(feature)?.clone())
    }

    /// 外部客户端工具（mysqldump / mysql 等）应使用的有效 SSL 配置。
    ///
    /// 应用自身在「首选」模式下若 TLS 握手失败会回退明文；但外部 CLI 不会自动回退
    /// （MySQL 的 `--ssl-mode=PREFERRED` 遇到不支持 TLS 的服务端会直接报错退出）。
    /// 因此这里按连接实际是否已回退为明文，把模式覆盖为 Disabled，保持 CLI 与连接状态一致。
    pub fn effective_ssl_config(&self) -> SslConfig {
        let mut ssl = self.config.ssl_config.clone();
        if self.tls_disabled {
            ssl.mode = SslMode::Disabled;
        }
        ssl
    }
}

/// 在固定物理连接上执行语句须走 `Executor` trait 方法（如 `Executor::execute(&mut conn, sql)`），
/// 而非 `RawSql::execute/fetch_all`——后者是 async fn，返回的 opaque future 会触发
/// "implementation of Executor is not general enough" 推断冲突；前者直接返回 BoxFuture。
/// `&str` 的 Execute 实现不携带参数（简单文本协议），与 sqlx::raw_sql 行为一致。
const _: () = ();

/// 数据浏览路径的轻量元数据：主键列 + 带精度的列类型（COLUMN_TYPE）
#[derive(Debug, Clone)]
pub(crate) struct BrowseTableMeta {
    pub pk_columns: Vec<String>,
    /// (列名, COLUMN_TYPE)，如 ("id", "int(11)") / ("payload", "json")
    pub column_meta: Vec<(String, String)>,
}

/// 元数据缓存条目：对象树、表结构或 schema 快照
#[derive(Clone)]
pub(crate) enum MetadataCacheValue {
    ObjectTree(Vec<DatabaseObject>),
    // 表结构比其它变体大得多，装箱避免整个枚举按最大变体分配
    TableStructure(Box<TableStructure>),
    SchemaSnapshot(SchemaSnapshot),
    /// 表浏览的 PK + 列类型：数据页每次打开/翻页/筛选都要用，独立缓存避免重复查 I_S
    BrowseMeta(Arc<BrowseTableMeta>),
}

impl ConnectionManager {
    pub fn new() -> Self {
        Self {
            connections: Arc::new(RwLock::new(HashMap::new())),
            pg_pools: Arc::new(Mutex::new(HashMap::new())),
            tunnel_factory: None,
        }
    }

    /// 带 SSH 隧道工厂构造：专业版在应用启动时使用。
    pub fn with_tunnel_factory(factory: TunnelFactory) -> Self {
        Self {
            tunnel_factory: Some(factory),
            ..Self::new()
        }
    }

    /// 当前可用的隧道工厂；免费版返回 None
    pub(crate) fn tunnel_factory(&self) -> Option<&TunnelFactory> {
        self.tunnel_factory.as_ref()
    }

    /// 连接的展示信息（名称、主机、端口），供审计日志记录操作来源
    pub async fn connection_meta(&self, connection_id: &str) -> Option<(String, String, u16)> {
        let connections = self.connections.read().await;
        connections.get(connection_id).map(|conn| {
            (
                conn.config.name.clone(),
                conn.config.host.clone(),
                conn.config.port,
            )
        })
    }

    /// 连接资源快照：供专业版模块读取配置与连接池，避免长时间持有连接表读锁。
    pub async fn connection_snapshot(&self, connection_id: &str) -> Result<ConnectionSnapshot> {
        let connections = self.connections.read().await;
        let conn = connections
            .get(connection_id)
            .ok_or_else(|| anyhow!("连接 {} 不存在或已断开", connection_id))?;
        let pool = conn
            .pool
            .as_ref()
            .ok_or_else(|| anyhow!("连接 {} 未建立", connection_id))?
            .clone();
        Ok(ConnectionSnapshot {
            config: conn.config.clone(),
            pool,
            ssl_config: conn.effective_ssl_config(),
            tunnel_local_port: conn.tunnel.as_ref().map(|tunnel| tunnel.local_port()),
            tls_disabled: conn.tls_disabled,
        })
    }

    /// 外部客户端执行的脚本绕过了连接池，元数据缓存不会自动失效，
    /// 必须手动清空，否则对象树/表结构会在 TTL（30s）内返回执行前的旧快照。
    pub async fn invalidate_metadata_cache(&self, connection_id: &str) {
        let connections = self.connections.read().await;
        if let Some(conn) = connections.get(connection_id) {
            conn.metadata_cache.lock().await.clear();
        }
    }
}

/// 连接资源快照
pub struct ConnectionSnapshot {
    pub config: ConnectionConfig,
    pub pool: AnyPool,
    /// 已按实际 TLS 回退状态修正的 SSL 配置
    pub ssl_config: SslConfig,
    /// SSH 隧道本地转发端口
    pub tunnel_local_port: Option<u16>,
    pub tls_disabled: bool,
}

impl Default for ConnectionManager {
    fn default() -> Self {
        Self::new()
    }
}
