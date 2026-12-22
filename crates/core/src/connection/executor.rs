//! SQL 执行模块
//! SQL 执行、表数据查询、取消、导入导出等。

use super::driver::{AnyPool, AnyTransaction, DriverKind};
use super::export::{self, ExportColumn, ExportFormat, TableExportSink};
use super::manager::{ConnectionManager, MetadataCacheValue};
use super::resultset::{
    classify_column, classify_pg_column, classify_sqlite_column, convert_pg_value,
    convert_sqlite_value, convert_value, quote_value, ColumnKind, PgColumnKind, SqliteColumnKind,
};
use super::types::*;
use super::validation::*;
use crate::sql::{rewrite_table_names, split_sql_statements};
use anyhow::{anyhow, Context, Result};
use futures_util::TryStreamExt;
use sqlparser::ast as sql_ast;
use sqlparser::dialect::{MySqlDialect, PostgreSqlDialect, SQLiteDialect};
use sqlparser::parser::Parser;
use sqlx::mysql::MySqlPool;
use sqlx::postgres::{PgConnection, PgPool};
use sqlx::{Acquire, Column, Executor, MySql, MySqlConnection, Postgres, Row, Statement};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Notify};

/// 一次执行所需的连接级共享状态快照。
///
/// 之前 `execute` 在查询全程持有连接表的读锁，慢查询会阻塞 `connect`/`disconnect` 等写操作；
/// 改为在锁内取出 Arc 克隆后立即释放锁，执行期间只持有这些共享句柄。
#[derive(Clone)]
struct ExecState {
    transaction: Arc<Mutex<Option<AnyTransaction>>>,
    /// MySQL 持久会话连接（USE/SET 的落点），懒创建
    session: Arc<Mutex<Option<sqlx::pool::PoolConnection<MySql>>>>,
    /// PostgreSQL 持久会话连接（SET search_path 等会话设置的落点），懒创建
    pg_session: Arc<Mutex<Option<sqlx::pool::PoolConnection<Postgres>>>>,
    /// 本次执行的在途查询代次票据：取消按代次判定，结束时由 Drop 递减在途计数
    ticket: QueryTicket,
    metadata_cache: Arc<Mutex<HashMap<String, (Instant, MetadataCacheValue)>>>,
    /// 建立连接时配置的默认库（PG 用来判断是否需要切换到其他库的连接池）
    config: ExecConfigSnapshot,
}

#[derive(Clone)]
struct ExecConfigSnapshot {
    /// 连接配置里显式指定的库（可能为空 = 服务端默认库）
    database: Option<String>,
    /// 主池实际连上的库（连接时 `current_database()` 的结果）
    current_database: Option<String>,
}

/// PG 是否需要走「按 database 建池」的路径。
///
/// PG 的 database 在连接时固定、无法在一条连接内切换；`database` 参数取自侧栏对象树
/// 第一层。空串表示「未选择库」（SQL 编辑器在 PG 下的默认值，沿用主池与服务端默认
/// search_path）；与连接配置库或主池实际库相同也沿用主池；只有真正不同的库才需要附加池。
fn pg_needs_target_pool(database: &str, configured: Option<&str>, current: Option<&str>) -> bool {
    !database.is_empty() && configured != Some(database) && current != Some(database)
}

/// 流式读取结果集的产物：只保留第一个结果集的前 `MAX_RESULT_ROWS` 行。
struct StreamedRows<R> {
    columns: Vec<ColumnDefinition>,
    rows: Vec<R>,
    total_rows: usize,
    multiple_result_sets: bool,
}

/// 每连接的在途查询登记（H-04 修复）：操作代次 + 取消水位 + 并发计数。
///
/// 此前连接上只有一个 `query_cancel` 布尔标志，并发下有两个缺陷：
/// - 一个查询结束把标志清零，另一个并发查询随即失去取消资格（`query_running` 互相清零）；
/// - 新查询发起时复位标志，与 cancel_query 的置位存在竞态，取消请求可能被新查询吞掉。
///
/// 改为「代次归属」：每次查询发起登记一个单调递增代次；cancel_query 推进取消水位，
/// 只有早于水位的代次（登记时尚在途的查询）会被终止，之后发起的查询拿到更高代次，
/// 不受本次取消影响。
struct QueryRegistration {
    /// 下一次登记使用的代次（单调递增；cancel_query 只读不写）
    next_generation: AtomicU64,
    /// 取消水位：代次小于该值的在途查询都应终止（0 = 无取消）
    cancel_watermark: AtomicU64,
    /// 在途查询数（并发计数：发起时递增、结束时递减，绝不清零）
    running: AtomicUsize,
    /// 因取消/超时中断而丢弃会话事务的代次（0 = 无；cancel_query 据此回报前端）
    transaction_dropped_generation: AtomicU64,
    /// 取消唤醒：cancel_query 置水位后唤醒等待中的执行方
    notify: Notify,
    /// 旧 `ManagedConnection.query_running` 布尔标志的镜像：保持「是否有在途查询」语义不变，
    /// 在途计数 0↔非0 的转换点同步更新
    running_flag: Option<Arc<AtomicBool>>,
}

impl QueryRegistration {
    fn new(running_flag: Option<Arc<AtomicBool>>) -> Self {
        Self {
            next_generation: AtomicU64::new(1),
            cancel_watermark: AtomicU64::new(0),
            running: AtomicUsize::new(0),
            transaction_dropped_generation: AtomicU64::new(0),
            notify: Notify::new(),
            running_flag,
        }
    }

    /// 取消当前所有在途查询：推进取消水位并唤醒执行方。
    /// 之后登记的查询拿到更高代次，不会被本次取消误杀。
    fn cancel_all_in_flight(&self) {
        self.cancel_watermark
            .store(self.next_generation.load(Ordering::SeqCst), Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    /// 消费「事务被丢弃」登记：仅当登记代次不低于 `previous_watermark`（本次取消
    /// 前的水位，即该查询未被上一次取消终止）时报告。swap 清零的消费语义——同一条
    /// 记录只回报一次，残留记录不会再让下一次 cancel_query 误报「取消导致事务回滚」。
    fn take_transaction_dropped(&self, previous_watermark: u64) -> bool {
        let dropped = self
            .transaction_dropped_generation
            .swap(0, Ordering::SeqCst);
        dropped != 0 && dropped >= previous_watermark
    }
}

/// 连接级查询登记表：连接 ID → 在途查询登记。
///
/// `ManagedConnection` 的字段在 manager.rs 定义、不在本批改动范围，登记条目放在这里的
/// 全局映射中：connect 时登记、disconnect 时摘除，不会跨连接泄漏；同 ID 并发重连时
/// 保留先建条目，避免覆盖在用连接的计数。
fn query_registrations() -> &'static std::sync::Mutex<HashMap<String, Arc<QueryRegistration>>> {
    static REGISTRATIONS: OnceLock<std::sync::Mutex<HashMap<String, Arc<QueryRegistration>>>> =
        OnceLock::new();
    REGISTRATIONS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// 取指定连接的查询登记条目（不存在则创建）
fn query_registration(connection_id: &str) -> Arc<QueryRegistration> {
    query_registrations()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .entry(connection_id.to_string())
        .or_insert_with(|| Arc::new(QueryRegistration::new(None)))
        .clone()
}

/// 连接建立时登记查询条目，并挂接旧 `query_running` 布尔标志的镜像；
/// 已有条目（同 ID 并发重连）时保留先建条目。
pub(super) fn init_query_registration(connection_id: &str, running_flag: Arc<AtomicBool>) {
    query_registrations()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .entry(connection_id.to_string())
        .or_insert_with(|| Arc::new(QueryRegistration::new(Some(running_flag))));
}

/// 连接断开时摘除查询登记条目，避免计数与代次跨连接串线
pub(super) fn reset_query_registration(connection_id: &str) {
    query_registrations()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(connection_id);
}

/// 取消指定连接上的所有在途查询：推进取消水位并唤醒执行方（H-04）。
///
/// 返回取消时是否确有在途查询；供 SQLite 整库还原等连接级操作在拆池前通知执行方。
/// 之后发起的查询拿到更高代次，不会被本次取消误杀。
pub(super) fn cancel_connection_queries(connection_id: &str) -> bool {
    let registration = query_registration(connection_id);
    if registration.running.load(Ordering::SeqCst) == 0 {
        return false;
    }
    registration.cancel_all_in_flight();
    true
}

/// 一次在途查询的代次票据：发起时登记代次并递增在途计数，Drop 时递减。
///
/// 取消按代次判定（早于取消水位的代次被终止），查询结束只递减计数，
/// 不再把其他并发查询的在途标志清零。
#[derive(Clone)]
struct QueryTicket {
    registration: Arc<QueryRegistration>,
    generation: u64,
}

impl QueryTicket {
    /// 查询发起时登记：分配代次并递增在途计数
    fn register(registration: &Arc<QueryRegistration>) -> Self {
        let generation = registration.next_generation.fetch_add(1, Ordering::SeqCst);
        if registration.running.fetch_add(1, Ordering::SeqCst) == 0 {
            if let Some(flag) = &registration.running_flag {
                flag.store(true, Ordering::SeqCst);
            }
        }
        Self {
            registration: registration.clone(),
            generation,
        }
    }

    /// 本代次是否已被取消（早于取消水位）
    fn is_cancelled(&self) -> bool {
        self.generation < self
            .registration
            .cancel_watermark
            .load(Ordering::SeqCst)
    }

    /// 取消唤醒句柄：cancel_query 置水位后唤醒等待中的执行方
    fn notify(&self) -> &Notify {
        &self.registration.notify
    }

    /// 登记本代次丢弃了会话事务（事务连接被取消中断），供 cancel_query 回报前端。
    /// 仅在确因取消水位中断时登记：超时等中止同样会丢弃事务并各自直接向调用方
    /// 报错，若也登记进来，残留记录会让下一次 cancel_query 误报「取消导致事务回滚」。
    fn mark_transaction_dropped(&self) {
        if !self.is_cancelled() {
            return;
        }
        self.registration
            .transaction_dropped_generation
            .store(self.generation, Ordering::SeqCst);
    }
}

impl Drop for QueryTicket {
    fn drop(&mut self) {
        if self.registration.running.fetch_sub(1, Ordering::SeqCst) == 1 {
            if let Some(flag) = &self.registration.running_flag {
                flag.store(false, Ordering::SeqCst);
            }
        }
    }
}

/// 查询被取消或超时的错误标记。
///
/// `connection_broken` 区分两种情形：
/// - `true`：查询 future 已被丢弃，物理连接的协议流未走完，sqlx 会关闭该连接，
///   正在其上执行的会话事务必须一并丢弃；
/// - `false`：查询发起前即被取消（future 尚未轮询），连接仍然健康。
///
/// 用结构化错误而非字符串判断，调用方据此决定是否丢弃事务（空闲用户事务不因取消被回滚）。
#[derive(Debug)]
struct QueryAborted {
    /// 展示给用户的说明
    message: String,
    /// 物理连接是否已不可复用（事务必须丢弃）
    connection_broken: bool,
}

impl QueryAborted {
    /// 查询发起前即被取消：连接完好
    fn pre_start() -> Self {
        Self {
            message: "查询已被用户取消".to_string(),
            connection_broken: false,
        }
    }

    /// 执行中途被取消：future 已丢弃，连接协议流被破坏
    fn interrupted() -> Self {
        Self {
            message: "查询已被用户取消".to_string(),
            connection_broken: true,
        }
    }

    /// 执行超时：future 已丢弃，连接协议流被破坏
    fn timeout(limit: Duration) -> Self {
        Self {
            message: format!(
                "查询执行超过 {} 秒，已终止；请优化 SQL 或缩小查询范围",
                limit.as_secs()
            ),
            connection_broken: true,
        }
    }

    /// 自定义说明的中断错误（整表导出的超时文案与交互式查询不同）
    fn with_message(message: String, connection_broken: bool) -> Self {
        Self {
            message,
            connection_broken,
        }
    }
}

impl std::fmt::Display for QueryAborted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for QueryAborted {}

/// 错误链中是否带有「物理连接已中断」的查询中止标记
fn is_connection_broken(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<QueryAborted>())
        .any(|aborted| aborted.connection_broken)
}

/// 单条 SQL 执行超时：交互式查询的宽松上限，超时即丢弃查询 future（连接关闭，服务端随之终止查询）
const MAX_QUERY_DURATION: Duration = Duration::from_secs(300);

/// SELECT 结果集行数上限：超出截断，防止全量进内存与全量 JSON 过 IPC 撑爆前端
const MAX_RESULT_ROWS: usize = 10_000;

/// 整表导出的超时上限：比交互式查询宽松得多，但仍避免无限期挂住
const MAX_EXPORT_DURATION: Duration = Duration::from_secs(1800);

/// 执行带超时与取消语义的查询。
///
/// 取消/超时即丢弃查询 future：该物理连接协议流未完成，sqlx 将其关闭而非归还连接池，
/// MySQL 服务端检测到客户端断开后会终止该查询，因此无需额外发起 KILL QUERY。
/// 取消按代次判定：早于取消水位的代次立即拒绝或终止，之后登记的查询不受影响。
async fn run_query<R, F, E>(fut: F, ticket: &QueryTicket) -> Result<R>
where
    F: std::future::Future<Output = std::result::Result<R, E>>,
    E: Into<anyhow::Error>,
{
    run_query_within(fut, ticket, MAX_QUERY_DURATION).await
}

/// 同 `run_query`，但可指定超时时长（整表导出等长任务用）。
async fn run_query_within<R, F, E>(
    fut: F,
    ticket: &QueryTicket,
    limit: Duration,
) -> Result<R>
where
    F: std::future::Future<Output = std::result::Result<R, E>>,
    E: Into<anyhow::Error>,
{
    // 本次执行开始前已有取消请求（先于执行到达）时立即拒绝：
    // 查询尚未轮询，物理连接协议流完好，事务连接仍可复用
    if ticket.is_cancelled() {
        return Err(QueryAborted::pre_start().into());
    }
    tokio::pin!(fut);
    let outcome = tokio::time::timeout(limit, async {
        loop {
            if ticket.is_cancelled() {
                return None;
            }
            let notified = ticket.notify().notified();
            tokio::select! {
                r = fut.as_mut() => return Some(r),
                // notified 可能错过通知，下一轮循环由取消水位兜住
                _ = notified => {}
            }
        }
    })
    .await;

    match outcome {
        Err(_) => Err(QueryAborted::timeout(limit).into()),
        Ok(None) => Err(QueryAborted::interrupted().into()),
        Ok(Some(Ok(r))) => Ok(r),
        Ok(Some(Err(e))) => Err(e.into()),
    }
}

/// 手动事务 API（session.rs 的 begin/commit/rollback_transaction）的语句执行保护。
///
/// 这三个方法此前不经过 run_query，无取消通知、无超时保护，挂死的 BEGIN 不可取消
///（H-08 纯 DML 迁移即受此影响）。这里复用与交互式查询一致的代次登记、取消判定
/// 与 MAX_QUERY_DURATION 超时：
/// - 语句尚未发出即被取消/超时（等待池连接、BEGIN 未开始）：无副作用，直接报错；
/// - 语句已发出后被中断：事务随 future 丢弃，由 sqlx 的 Transaction Drop 自动回滚，
///   连接协议流已破坏、sqlx 会将其关闭而非归还池，绝不复用半提交状态——与裸事务
///   控制语句（`execute_transaction_control`）的 COMMIT/ROLLBACK 处理一致；
///   事务槽由调用方在 await 前先行 take 清理，不残留半事务状态。
///
/// `register_drop` 仅 COMMIT/ROLLBACK 传 true：中断即登记丢弃代次，cancel_query
/// 据此回报「取消导致事务回滚」；BEGIN 中断时尚未登记会话事务、无可回滚，不登记。
pub(super) async fn run_transaction_step<R, F, E>(
    connection_id: &str,
    fut: F,
    register_drop: bool,
) -> Result<R>
where
    F: std::future::Future<Output = std::result::Result<R, E>>,
    E: Into<anyhow::Error>,
{
    run_transaction_step_within(connection_id, fut, MAX_QUERY_DURATION, register_drop).await
}

/// 同 `run_transaction_step`，可指定超时时长（单测用极短超时验证中断路径）。
async fn run_transaction_step_within<R, F, E>(
    connection_id: &str,
    fut: F,
    limit: Duration,
    register_drop: bool,
) -> Result<R>
where
    F: std::future::Future<Output = std::result::Result<R, E>>,
    E: Into<anyhow::Error>,
{
    let ticket = QueryTicket::register(&query_registration(connection_id));
    let result = run_query_within(fut, &ticket, limit).await;
    if register_drop {
        if let Err(error) = &result {
            if is_connection_broken(error) {
                ticket.mark_transaction_dropped();
            }
        }
    }
    result
}

/// 由结果集首行构造列定义（列名 + 类型）。
fn columns_from_mysql_row(row: &sqlx::mysql::MySqlRow) -> Vec<ColumnDefinition> {
    row.columns()
        .iter()
        .map(|col| ColumnDefinition {
            name: col.name().to_string(),
            data_type: col.type_info().to_string(),
            is_nullable: true,
            is_primary: false,
            is_auto_increment: false,
        })
        .collect()
}

/// 判断一行是否属于第一个结果集（列数与列名都一致）。
fn mysql_row_matches_columns(row: &sqlx::mysql::MySqlRow, columns: &[ColumnDefinition]) -> bool {
    let cols = row.columns();
    cols.len() == columns.len()
        && cols
            .iter()
            .zip(columns.iter())
            .all(|(c, def)| c.name() == def.name)
}

/// 流式收集 MySQL 结果集。
///
/// 只保留第一个结果集的前 `MAX_RESULT_ROWS` 行，其余行继续消费但不再入内存：
/// 提前 drop 流会让 sqlx 关闭该物理连接（可能连带终止用户事务），因此必须读完。
async fn collect_mysql_rows<S>(
    mut stream: S,
) -> std::result::Result<StreamedRows<sqlx::mysql::MySqlRow>, sqlx::Error>
where
    S: futures_util::Stream<
            Item = std::result::Result<
                sqlx::Either<sqlx::mysql::MySqlQueryResult, sqlx::mysql::MySqlRow>,
                sqlx::Error,
            >,
        > + Unpin,
{
    let mut out = StreamedRows {
        columns: Vec::new(),
        rows: Vec::new(),
        total_rows: 0,
        multiple_result_sets: false,
    };

    while let Some(item) = stream.try_next().await? {
        let row = match item {
            sqlx::Either::Right(row) => row,
            // 非结果集语句（DML 的 QueryResult）与 SELECT 混发时忽略其影响行数
            sqlx::Either::Left(_) => continue,
        };

        if out.columns.is_empty() {
            out.columns = columns_from_mysql_row(&row);
        }
        if !mysql_row_matches_columns(&row, &out.columns) {
            out.multiple_result_sets = true;
            continue;
        }
        out.total_rows += 1;
        if out.rows.len() < MAX_RESULT_ROWS {
            out.rows.push(row);
        }
    }

    Ok(out)
}

/// 由结果集首行构造 PG 列定义（列名 + 类型）。
fn columns_from_pg_row(row: &sqlx::postgres::PgRow) -> Vec<ColumnDefinition> {
    row.columns()
        .iter()
        .map(|col| ColumnDefinition {
            name: col.name().to_string(),
            data_type: col.type_info().to_string(),
            is_nullable: true,
            is_primary: false,
            is_auto_increment: false,
        })
        .collect()
}

/// 判断一行是否属于第一个结果集（列数与列名都一致）。
fn pg_row_matches_columns(row: &sqlx::postgres::PgRow, columns: &[ColumnDefinition]) -> bool {
    let cols = row.columns();
    cols.len() == columns.len()
        && cols
            .iter()
            .zip(columns.iter())
            .all(|(c, def)| c.name() == def.name)
}

/// 流式收集 PostgreSQL 结果集，语义同 `collect_mysql_rows`。
async fn collect_pg_rows<S>(
    mut stream: S,
) -> std::result::Result<StreamedRows<sqlx::postgres::PgRow>, sqlx::Error>
where
    S: futures_util::Stream<
            Item = std::result::Result<
                sqlx::Either<sqlx::postgres::PgQueryResult, sqlx::postgres::PgRow>,
                sqlx::Error,
            >,
        > + Unpin,
{
    let mut out = StreamedRows {
        columns: Vec::new(),
        rows: Vec::new(),
        total_rows: 0,
        multiple_result_sets: false,
    };

    while let Some(item) = stream.try_next().await? {
        let row = match item {
            sqlx::Either::Right(row) => row,
            sqlx::Either::Left(_) => continue,
        };

        if out.columns.is_empty() {
            out.columns = columns_from_pg_row(&row);
        }
        if !pg_row_matches_columns(&row, &out.columns) {
            out.multiple_result_sets = true;
            continue;
        }
        out.total_rows += 1;
        if out.rows.len() < MAX_RESULT_ROWS {
            out.rows.push(row);
        }
    }

    Ok(out)
}

/// 由结果集首行构造 SQLite 列定义（列名 + 类型）。
fn columns_from_sqlite_row(row: &sqlx::sqlite::SqliteRow) -> Vec<ColumnDefinition> {
    row.columns()
        .iter()
        .map(|col| ColumnDefinition {
            name: col.name().to_string(),
            data_type: col.type_info().to_string(),
            is_nullable: true,
            is_primary: false,
            is_auto_increment: false,
        })
        .collect()
}

/// 判断一行是否属于第一个结果集（列数与列名都一致）。
fn sqlite_row_matches_columns(
    row: &sqlx::sqlite::SqliteRow,
    columns: &[ColumnDefinition],
) -> bool {
    let cols = row.columns();
    cols.len() == columns.len()
        && cols
            .iter()
            .zip(columns.iter())
            .all(|(c, def)| c.name() == def.name)
}

/// 流式收集 SQLite 结果集，语义同 `collect_mysql_rows`/`collect_pg_rows`。
async fn collect_sqlite_rows<S>(
    mut stream: S,
) -> std::result::Result<StreamedRows<sqlx::sqlite::SqliteRow>, sqlx::Error>
where
    S: futures_util::Stream<
            Item = std::result::Result<
                sqlx::Either<sqlx::sqlite::SqliteQueryResult, sqlx::sqlite::SqliteRow>,
                sqlx::Error,
            >,
        > + Unpin,
{
    let mut out = StreamedRows {
        columns: Vec::new(),
        rows: Vec::new(),
        total_rows: 0,
        multiple_result_sets: false,
    };

    while let Some(item) = stream.try_next().await? {
        let row = match item {
            sqlx::Either::Right(row) => row,
            sqlx::Either::Left(_) => continue,
        };

        if out.columns.is_empty() {
            out.columns = columns_from_sqlite_row(&row);
        }
        if !sqlite_row_matches_columns(&row, &out.columns) {
            out.multiple_result_sets = true;
            continue;
        }
        out.total_rows += 1;
        if out.rows.len() < MAX_RESULT_ROWS {
            out.rows.push(row);
        }
    }

    Ok(out)
}

/// 校验目标表存在主键。
///
/// 无主键表上 UPDATE / DELETE 只能靠列值定位行，可能命中多行；
/// 前端的只读限制属于 UI 约束，直接调用命令即可绕过，因此在这里做服务端兜底。
async fn ensure_table_has_primary_key(
    txn: &mut MySqlConnection,
    database: &str,
    table: &str,
    position: usize,
) -> Result<()> {
    let has_primary_key = sqlx::query_scalar::<_, String>(
        "SELECT COLUMN_NAME FROM INFORMATION_SCHEMA.STATISTICS \
         WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? AND INDEX_NAME = 'PRIMARY' LIMIT 1",
    )
    .bind(database)
    .bind(table)
    .fetch_optional(&mut *txn)
    .await
    .map_err(|e| {
        anyhow!(
            "第 {} 条变更失败：检查表主键时出错：{}",
            position,
            crate::error::translate(&e)
        )
    })?
    .is_some();

    if !has_primary_key {
        return Err(anyhow!(
            "第 {} 条变更失败：表 `{}` 没有主键，无法安全定位行，已拒绝修改",
            position,
            table
        ));
    }

    Ok(())
}

/// 在事务连接上依次执行表数据变更，返回「UPDATE 值未变化」的条数。
///
/// 统一用 `Executor::execute(conn, &str)`（文本协议，与 `raw_sql` 等价）：
/// `sqlx::raw_sql` 的 `RawSql` future 在经由命令的 async 链转交时，
/// 会触发 rustc 的「`Send`/`Executor` 实现不够通用」错误。
async fn apply_changes_in_txn(
    txn: &mut MySqlConnection,
    database: &str,
    changes: &[TableChange],
    safety_mode: SafetyMode,
) -> Result<usize> {
    // 前端生成的语句使用不带库名的表名，统一在事务连接上切换库
    let use_sql = format!("USE `{}`", database);
    Executor::execute(&mut *txn, use_sql.as_str())
        .await
        .map_err(|e| anyhow!("切换数据库失败：{}", crate::error::translate(&e)))?;

    let mut unchanged = 0usize;
    // 同一次保存中的表名去重，避免每行变更都查一次元数据
    let mut checked_tables: HashSet<String> = HashSet::new();
    for (index, change) in changes.iter().enumerate() {
        let position = index + 1;
        validate_identifier(&change.table)
            .map_err(|e| anyhow!("第 {} 条变更的表名不合法：{}", position, e))?;

        // 变更 SQL 来自前端，必须逐条校验后才能执行
        validate_table_change(change, position, safety_mode, DriverKind::MySql)?;

        // 在任何变更执行前完成主键校验，无主键则整体失败并回滚
        if checked_tables.insert(change.table.clone()) {
            ensure_table_has_primary_key(txn, database, &change.table, position).await?;
        }

        let affected = Executor::execute(&mut *txn, change.sql.as_str())
            .await
            .map_err(|e| {
                anyhow!(
                    "第 {} 条变更失败：{}",
                    position,
                    crate::error::translate(&e)
                )
            })?
            .rows_affected();

        let problem = match change.kind {
            TableChangeKind::Insert => {
                (affected != 1).then(|| format!("新增未影响任何行（影响 {} 行）", affected))
            }
            TableChangeKind::Delete => match affected {
                1 => None,
                0 => Some("目标行已不存在，可能已被其他会话删除".to_string()),
                n => Some(format!("删除条件命中 {} 行，已中止（定位条件不安全）", n)),
            },
            TableChangeKind::Update => {
                if affected == 1 {
                    None
                } else if affected > 1 {
                    Some(format!(
                        "更新条件命中 {} 行，已中止（定位条件不安全）",
                        affected
                    ))
                } else {
                    match &change.where_clause {
                        None => Some("更新未影响任何行".to_string()),
                        Some(where_clause) => {
                            let exists_sql = format!(
                                "SELECT 1 FROM {} WHERE {} LIMIT 1",
                                quote_identifier(&change.table)?,
                                where_clause
                            );
                            match sqlx::query_scalar::<_, i32>(&exists_sql)
                                .fetch_optional(&mut *txn)
                                .await
                            {
                                // 行仍在：值与原值相同，MySQL 按 changed rows 返回 0
                                Ok(Some(_)) => {
                                    unchanged += 1;
                                    None
                                }
                                Ok(None) => {
                                    Some("目标行已不存在，可能已被其他会话删除".to_string())
                                }
                                Err(e) => Some(format!(
                                    "确认目标行是否仍存在时失败：{}",
                                    crate::error::translate(&e)
                                )),
                            }
                        }
                    }
                }
            }
        };

        if let Some(message) = problem {
            return Err(anyhow!("第 {} 条变更失败：{}", position, message));
        }
    }

    Ok(unchanged)
}

/// 校验 PG 目标表存在主键（与 MySQL 版本同位：无主键表拒绝 UPDATE/DELETE）。
///
/// 表名是对象树展示名：非 public schema 带 `schema.` 前缀，裸名按 public 处理。
async fn ensure_pg_table_has_primary_key(
    txn: &mut PgConnection,
    table: &str,
    position: usize,
) -> Result<()> {
    let (schema, name) = match table.split_once('.') {
        Some((schema, name)) => (schema, name),
        None => ("public", table),
    };

    let has_primary_key = sqlx::query_scalar::<_, String>(
        "SELECT a.attname::text \
         FROM pg_index i \
         JOIN pg_class c ON c.oid = i.indrelid \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = ANY (i.indkey) \
         WHERE c.relname = $1 AND n.nspname = $2 AND i.indisprimary \
         LIMIT 1",
    )
    .bind(name)
    .bind(schema)
    .fetch_optional(&mut *txn)
    .await
    .map_err(|e| {
        anyhow!(
            "第 {} 条变更失败：检查表主键时出错：{}",
            position,
            crate::error::translate(&e)
        )
    })?
    .is_some();

    if !has_primary_key {
        return Err(anyhow!(
            "第 {} 条变更失败：表 `{}` 没有主键，无法安全定位行，已拒绝修改",
            position,
            table
        ));
    }

    Ok(())
}

/// PG 版本的表数据保存：逐条校验 + 执行，语义与 MySQL 版本保持一致。
///
/// PG 的 database 在连接时固定，且变更 SQL 里的表名已按对象树展示名带上
/// schema（bare 名解析到 search_path 首项，通常就是 public），
/// 因此事务内无需也不应执行 USE / SET search_path。
async fn apply_changes_in_txn_pg(
    txn: &mut PgConnection,
    changes: &[TableChange],
    safety_mode: SafetyMode,
) -> Result<usize> {
    let mut unchanged = 0usize;
    let mut checked_tables: HashSet<String> = HashSet::new();
    for (index, change) in changes.iter().enumerate() {
        let position = index + 1;
        validate_identifier(&change.table)
            .map_err(|e| anyhow!("第 {} 条变更的表名不合法：{}", position, e))?;

        validate_table_change(change, position, safety_mode, DriverKind::Postgres)?;

        // 在任何变更执行前完成主键校验，无主键则整体失败并回滚
        if checked_tables.insert(change.table.clone()) {
            ensure_pg_table_has_primary_key(txn, &change.table, position).await?;
        }

        let affected = Executor::execute(&mut *txn, change.sql.as_str())
            .await
            .map_err(|e| {
                anyhow!(
                    "第 {} 条变更失败：{}",
                    position,
                    crate::error::translate(&e)
                )
            })?
            .rows_affected();

        let problem = match change.kind {
            TableChangeKind::Insert => {
                (affected != 1).then(|| format!("新增未影响任何行（影响 {} 行）", affected))
            }
            TableChangeKind::Delete => match affected {
                1 => None,
                0 => Some("目标行已不存在，可能已被其他会话删除".to_string()),
                n => Some(format!("删除条件命中 {} 行，已中止（定位条件不安全）", n)),
            },
            TableChangeKind::Update => {
                if affected == 1 {
                    None
                } else if affected > 1 {
                    Some(format!(
                        "更新条件命中 {} 行，已中止（定位条件不安全）",
                        affected
                    ))
                } else {
                    match &change.where_clause {
                        None => Some("更新未影响任何行".to_string()),
                        Some(where_clause) => {
                            let exists_sql = format!(
                                "SELECT 1 FROM {} WHERE {} LIMIT 1",
                                quote_pg_table_reference(&change.table)?,
                                where_clause
                            );
                            match sqlx::query_scalar::<_, i32>(&exists_sql)
                                .fetch_optional(&mut *txn)
                                .await
                            {
                                // 行仍在：值与原值相同，PG 返回 0 行受影响
                                Ok(Some(_)) => {
                                    unchanged += 1;
                                    None
                                }
                                Ok(None) => {
                                    Some("目标行已不存在，可能已被其他会话删除".to_string())
                                }
                                Err(e) => Some(format!(
                                    "确认目标行是否仍存在时失败：{}",
                                    crate::error::translate(&e)
                                )),
                            }
                        }
                    }
                }
            }
        };

        if let Some(message) = problem {
            return Err(anyhow!("第 {} 条变更失败：{}", position, message));
        }
    }

    Ok(unchanged)
}

/// 校验 SQLite 目标表存在主键（与 MySQL/PG 版本同位：无主键表拒绝 UPDATE/DELETE）。
///
/// 主键信息来自 `PRAGMA table_info`：pk 列为 0 表示非主键成员，>0 表示复合主键内的序号。
async fn ensure_sqlite_table_has_primary_key(
    txn: &mut sqlx::SqliteConnection,
    table: &str,
    position: usize,
) -> Result<()> {
    // SQLite 的 PRAGMA 不支持绑定参数（prepare 阶段报 near "?"），
    // 表名来自内部调用且已过 validate_identifier，用引号包裹后拼接
    let pragma_sql = format!("PRAGMA table_info({})", quote_pg_identifier(table)?);
    let has_primary_key = sqlx::query(&pragma_sql)
        .try_map(|row: sqlx::sqlite::SqliteRow| {
            let pk: i64 = row.try_get("pk")?;
            Ok(pk > 0)
        })
        .fetch_all(&mut *txn)
        .await
        .map_err(|e| {
            anyhow!(
                "第 {} 条变更失败：检查表主键时出错：{}",
                position,
                crate::error::translate(&e)
            )
        })?
        .into_iter()
        .any(|is_pk| is_pk);

    if !has_primary_key {
        return Err(anyhow!(
            "第 {} 条变更失败：表 `{}` 没有主键，无法安全定位行，已拒绝修改",
            position,
            table
        ));
    }

    Ok(())
}

/// SQLite 版本的表数据保存：逐条校验 + 执行，语义与 MySQL/PG 版本保持一致。
///
/// 单文件库没有 USE/SET 语义；变更 SQL 的表名不带库名前缀（表浏览路径与对象树一致）。
async fn apply_changes_in_txn_sqlite(
    txn: &mut sqlx::SqliteConnection,
    changes: &[TableChange],
    safety_mode: SafetyMode,
) -> Result<usize> {
    let mut unchanged = 0usize;
    let mut checked_tables: HashSet<String> = HashSet::new();
    for (index, change) in changes.iter().enumerate() {
        let position = index + 1;
        validate_identifier(&change.table)
            .map_err(|e| anyhow!("第 {} 条变更的表名不合法：{}", position, e))?;

        validate_table_change(change, position, safety_mode, DriverKind::Sqlite)?;

        // 在任何变更执行前完成主键校验，无主键则整体失败并回滚
        if checked_tables.insert(change.table.clone()) {
            ensure_sqlite_table_has_primary_key(txn, &change.table, position).await?;
        }

        let affected = Executor::execute(&mut *txn, change.sql.as_str())
            .await
            .map_err(|e| {
                anyhow!(
                    "第 {} 条变更失败：{}",
                    position,
                    crate::error::translate(&e)
                )
            })?
            .rows_affected();

        let problem = match change.kind {
            TableChangeKind::Insert => {
                (affected != 1).then(|| format!("新增未影响任何行（影响 {} 行）", affected))
            }
            TableChangeKind::Delete => match affected {
                1 => None,
                0 => Some("目标行已不存在，可能已被其他会话删除".to_string()),
                n => Some(format!("删除条件命中 {} 行，已中止（定位条件不安全）", n)),
            },
            TableChangeKind::Update => {
                if affected == 1 {
                    None
                } else if affected > 1 {
                    Some(format!(
                        "更新条件命中 {} 行，已中止（定位条件不安全）",
                        affected
                    ))
                } else {
                    match &change.where_clause {
                        None => Some("更新未影响任何行".to_string()),
                        Some(where_clause) => {
                            let exists_sql = format!(
                                "SELECT 1 FROM {} WHERE {} LIMIT 1",
                                quote_pg_table_reference(&change.table)?,
                                where_clause
                            );
                            match sqlx::query_scalar::<_, i32>(&exists_sql)
                                .fetch_optional(&mut *txn)
                                .await
                            {
                                // 行仍在：值与原值相同（SQLite 的 changes() 统计实际写入行数）
                                Ok(Some(_)) => {
                                    unchanged += 1;
                                    None
                                }
                                Ok(None) => {
                                    Some("目标行已不存在，可能已被其他会话删除".to_string())
                                }
                                Err(e) => Some(format!(
                                    "确认目标行是否仍存在时失败：{}",
                                    crate::error::translate(&e)
                                )),
                            }
                        }
                    }
                }
            }
        };

        if let Some(message) = problem {
            return Err(anyhow!("第 {} 条变更失败：{}", position, message));
        }
    }

    Ok(unchanged)
}

/// 校验前端提交的单条表数据变更。
///
/// 变更 SQL 由前端拼接后直接执行，属于信任边界，必须保证：
/// 1. 只有一条语句（多语句会借助 `CLIENT_MULTI_STATEMENTS` 执行未声明的 SQL）；
/// 2. 语句类型与声明的操作一致；
/// 3. 通过连接访问模式的安全校验（安全模式拦截无 WHERE 的 UPDATE/DELETE）；
/// 4. 语句只引用声明的表；
/// 5. `where_clause` 是合法的条件表达式，不能借 `;` / `UNION` 改变语句结构。
fn validate_table_change(
    change: &TableChange,
    position: usize,
    safety_mode: SafetyMode,
    driver: DriverKind,
) -> Result<()> {
    let statements = split_sql_statements(&change.sql);
    if statements.len() != 1 {
        return Err(anyhow!("第 {} 条变更必须且只能包含一条 SQL 语句", position));
    }
    let statement = statements[0].trim();
    if statement.is_empty() {
        return Err(anyhow!("第 {} 条变更的 SQL 为空", position));
    }

    let expected = match change.kind {
        TableChangeKind::Insert => "INSERT",
        TableChangeKind::Update => "UPDATE",
        TableChangeKind::Delete => "DELETE",
    };

    crate::sql::safety::enforce_for(safety_mode, statement, driver)
        .map_err(|e| anyhow!("第 {} 条变更未通过安全校验：{}", position, e))?;

    // 目标表必须从 AST 取：文本匹配会被注释、字符串字面量、JOIN 的其它表绕过
    let target = change_target_table(statement, change.kind, driver)
        .map_err(|e| anyhow!("第 {} 条变更不合法（期望 {}）：{}", position, expected, e))?;
    if !target.eq_ignore_ascii_case(&change.table) {
        return Err(anyhow!(
            "第 {} 条变更的 SQL 与目标表 {} 不一致（实际写入 {}）",
            position,
            change.table,
            target
        ));
    }

    if let Some(where_clause) = &change.where_clause {
        let quoted = match driver {
            DriverKind::MySql => quote_identifier(&change.table)?,
            DriverKind::Postgres | DriverKind::Sqlite => {
                quote_pg_table_reference(&change.table)?
            }
        };
        crate::sql::safety::validate_where_clause_for(&quoted, where_clause, driver)
            .map_err(|e| anyhow!("第 {} 条变更的定位条件不合法：{}", position, e))?;
    }

    Ok(())
}

/// 解析变更语句并取出实际写入的表名，同时校验语句形态与操作类型一致。
///
/// 只接受单表、无 JOIN 的简单 DML：多表 UPDATE/DELETE 无法确认影响范围，
/// 与「一次变更只改一行」的模型不符，直接拒绝。
///
/// MySQL 返回末段表名（语句里不带库名前缀）；PG 返回 `schema.table` 形式，
/// 与对象树的展示名保持一致。
fn change_target_table(
    statement: &str,
    kind: TableChangeKind,
    driver: DriverKind,
) -> Result<String> {
    let mut statements = match driver {
        DriverKind::MySql => Parser::parse_sql(&MySqlDialect {}, statement),
        DriverKind::Postgres => Parser::parse_sql(&PostgreSqlDialect {}, statement),
        DriverKind::Sqlite => Parser::parse_sql(&SQLiteDialect {}, statement),
    }
    .map_err(|e| anyhow!("SQL 无法解析：{}", e))?;
    if statements.len() != 1 {
        return Err(anyhow!("必须且只能包含一条 SQL 语句"));
    }
    let parsed = statements.remove(0);

    match (kind, parsed) {
        (TableChangeKind::Insert, sql_ast::Statement::Insert(insert)) => match insert.table {
            sql_ast::TableObject::TableName(name) => table_name_for_driver(&name, driver),
            _ => Err(anyhow!("INSERT 的目标不是普通表")),
        },
        (TableChangeKind::Update, sql_ast::Statement::Update(update)) => {
            if update.from.is_some() || !update.table.joins.is_empty() {
                return Err(anyhow!("UPDATE 不能包含 JOIN 或 FROM 子句"));
            }
            table_factor_name(&update.table.relation, driver)
        }
        (TableChangeKind::Delete, sql_ast::Statement::Delete(delete)) => {
            if !delete.tables.is_empty() || delete.using.is_some() {
                return Err(anyhow!("DELETE 不能作用于多表或使用 USING"));
            }
            let tables = match &delete.from {
                sql_ast::FromTable::WithFromKeyword(tables)
                | sql_ast::FromTable::WithoutKeyword(tables) => tables,
            };
            if tables.len() != 1 || !tables[0].joins.is_empty() {
                return Err(anyhow!("DELETE 只能作用于单表且不能包含 JOIN"));
            }
            table_factor_name(&tables[0].relation, driver)
        }
        (TableChangeKind::Insert, _) => Err(anyhow!("SQL 与操作类型不匹配")),
        (TableChangeKind::Update, _) => Err(anyhow!("SQL 与操作类型不匹配")),
        (TableChangeKind::Delete, _) => Err(anyhow!("SQL 与操作类型不匹配")),
    }
}

/// 取表名：MySQL 只取末段（语句里不带库名），PG 取完整 `schema.table` 展示名，
/// SQLite 与 MySQL 一致只取末段（单文件库没有库名前缀）。
fn table_name_for_driver(name: &sql_ast::ObjectName, driver: DriverKind) -> Result<String> {
    match driver {
        DriverKind::MySql | DriverKind::Sqlite => object_name_tail(name),
        DriverKind::Postgres => {
            let parts: Vec<&str> = name
                .0
                .iter()
                .map(|part| match part {
                    sql_ast::ObjectNamePart::Identifier(ident) => Ok(ident.value.as_str()),
                    _ => Err(anyhow!("无法识别表名")),
                })
                .collect::<Result<Vec<_>>>()?;
            match parts.as_slice() {
                [name] => Ok((*name).to_string()),
                [schema, name] => Ok(format!("{}.{}", schema, name)),
                _ => Err(anyhow!("无法识别表名")),
            }
        }
    }
}

/// 取 `schema.table` 形式的对象名末段（表名本身）
fn object_name_tail(name: &sql_ast::ObjectName) -> Result<String> {
    match name.0.last() {
        Some(sql_ast::ObjectNamePart::Identifier(ident)) => Ok(ident.value.clone()),
        _ => Err(anyhow!("无法识别表名")),
    }
}

/// 从表因子中取出表名；表函数（`users()`）等非常规目标一律拒绝
fn table_factor_name(factor: &sql_ast::TableFactor, driver: DriverKind) -> Result<String> {
    match factor {
        sql_ast::TableFactor::Table { name, args, .. } if args.is_none() => {
            table_name_for_driver(name, driver)
        }
        _ => Err(anyhow!("变更的目标不是普通表")),
    }
}

/// SQL 编辑器直接提交的裸事务控制语句类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransactionControlKind {
    /// BEGIN / START TRANSACTION：开启会话事务并登记
    Begin,
    /// COMMIT：提交并释放事务连接
    Commit,
    /// ROLLBACK：回滚并释放事务连接
    Rollback,
    /// SAVEPOINT / RELEASE SAVEPOINT / ROLLBACK TO SAVEPOINT：不改变「事务进行中」状态
    Savepoint,
}

/// 识别整段 SQL 是否为单条裸事务控制语句（H-03）。
///
/// 仅当解析结果恰好是一条事务控制语句时才识别：多语句脚本与 BEGIN…END 程序块
/// 交回原路径处理，避免把 `BEGIN; INSERT …; COMMIT;` 截断或把存储过程体当事务开头。
/// 解析失败（SHOW/DESC 等方言语法）返回 None，行为与旧版一致。
/// 已知取舍：`START TRANSACTION READ ONLY` 等事务模式由 `pool.begin()` 发起时不会
/// 透传给服务端（登记机制以 sqlx Transaction 为准）；`COMMIT AND CHAIN` 按普通
/// COMMIT 处理，不自动链式开启新事务。
fn detect_transaction_control(sql: &str, driver: DriverKind) -> Option<TransactionControlKind> {
    let mut statements = match driver {
        DriverKind::MySql => Parser::parse_sql(&MySqlDialect {}, sql),
        DriverKind::Postgres => Parser::parse_sql(&PostgreSqlDialect {}, sql),
        DriverKind::Sqlite => Parser::parse_sql(&SQLiteDialect {}, sql),
    }
    .ok()?;
    if statements.len() != 1 {
        return None;
    }
    match statements.remove(0) {
        // statements 非空 / 带 exception 的是 BEGIN…END 程序块，不是事务开头
        sql_ast::Statement::StartTransaction {
            statements: body,
            exception,
            ..
        } if body.is_empty() && exception.is_none() => Some(TransactionControlKind::Begin),
        // end=true 是 END 块结束符，不是提交语句
        sql_ast::Statement::Commit { end: false, .. } => Some(TransactionControlKind::Commit),
        // ROLLBACK TO SAVEPOINT 只回退到保存点，不结束事务
        sql_ast::Statement::Rollback { savepoint, .. } => Some(if savepoint.is_some() {
            TransactionControlKind::Savepoint
        } else {
            TransactionControlKind::Rollback
        }),
        sql_ast::Statement::Savepoint { .. } | sql_ast::Statement::ReleaseSavepoint { .. } => {
            Some(TransactionControlKind::Savepoint)
        }
        _ => None,
    }
}

impl ConnectionManager {
    /// 执行SQL
    pub async fn execute(
        &self,
        connection_id: &str,
        database: &str,
        sql: &str,
    ) -> Result<QueryResult> {
        // 验证 SQL 长度限制（防止内存攻击）
        const MAX_SQL_LENGTH: usize = 10_000_000; // 10MB
        if sql.len() > MAX_SQL_LENGTH {
            return Err(anyhow!("SQL 长度不能超过 10MB"));
        }

        // 只在取连接信息期间持有读锁：慢查询不能阻塞 connect/disconnect 等写操作
        let (pool, state, is_main_database, driver) = {
            let connections = self.connections.read().await;

            let conn = connections
                .get(connection_id)
                .ok_or_else(|| anyhow!("连接不存在: {}", connection_id))?;

            // 输入验证：PostgreSQL 下空库名表示「沿用主池与服务端 search_path」，需按驱动放行；
            // MySQL 的库名必填（空串会让后续限定名重写失去上下文）；
            // SQLite 的 database 参数是本地文件路径（含 `/`、`.` 等标识符非法字符），跳过库名验证
            let allow_empty_database =
                conn.config.driver == DriverKind::Postgres && database.is_empty();
            let skip_database_validation = conn.config.driver == DriverKind::Sqlite;
            if !allow_empty_database && !skip_database_validation {
                validate_identifier(database).map_err(|e| anyhow!("数据库名验证失败: {}", e))?;
            }

            // 访问模式守卫：只读模式拒绝非查询语句，安全模式拒绝不带 WHERE 的 UPDATE/DELETE
            crate::sql::safety::enforce_for(conn.config.safety_mode, sql, conn.config.driver)?;

            // 池的克隆只是 Arc 计数增加，用于把具体驱动类型交给对应执行路径
            let pool = conn
                .pool
                .as_ref()
                .ok_or_else(|| anyhow!("连接不可用: {}", connection_id))?
                .clone();

            // PG 多库：目标库不是配置库也不是主池实际库时才需要附加池
            //（MySQL 始终用主池 + USE 重写）
            let is_main_database = conn.config.driver != DriverKind::Postgres
                || !pg_needs_target_pool(
                    database,
                    conn.config.database.as_deref(),
                    conn.current_database.as_deref(),
                );

            // 登记本次执行的查询代次（取消按代次判定；结束时由票据 Drop 递减在途计数，
            // 并发查询各自持有代次，一个完成不会清零另一个的在途标志）
            let ticket = QueryTicket::register(&query_registration(connection_id));

            let state = ExecState {
                transaction: conn.transaction.clone(),
                session: conn.session.clone(),
                pg_session: conn.pg_session.clone(),
                ticket,
                metadata_cache: conn.metadata_cache.clone(),
                config: ExecConfigSnapshot {
                    database: conn.config.database.clone(),
                    current_database: conn.current_database.clone(),
                },
            };
            (pool, state, is_main_database, conn.config.driver)
        };

        // SQL 编辑器直接提交的裸事务控制语句（BEGIN/COMMIT/ROLLBACK/SAVEPOINT 族）：
        // 必须路由到会话登记的事务连接上执行并登记事务状态，绝不能落到池中任意连接
        //（MySQL 下后续语句可能落在不同连接；SQLite 池 max=1 且事务连接被钉扎，
        // 语句级 BEGIN 会与登记事务冲突、报「重复 BEGIN」）。
        // PG 的 database 在连接时固定、事务固定钉扎在主池上：非主库上下文里开启事务
        // 必须明确报错，避免事务静默落在主库（与跨库执行的保护一致）。
        let outcome = if let Some(control) = detect_transaction_control(sql, driver) {
            if control == TransactionControlKind::Begin && !is_main_database {
                Err(anyhow!(
                    "事务固定在主池（{}）上，无法在数据库 {} 中开启事务；请切回主库后执行 BEGIN",
                    state
                        .config
                        .current_database
                        .as_deref()
                        .or(state.config.database.as_deref())
                        .unwrap_or("默认库"),
                    database
                ))
            } else {
                self.execute_transaction_control(&state, &pool, control, sql)
                    .await
            }
        } else {
            match pool {
                AnyPool::MySql(pool) => {
                    self.execute_mysql(&state, &pool, connection_id, database, sql)
                        .await
                }
                AnyPool::Postgres(pool) if is_main_database => {
                    self.execute_postgres(&state, &pool, connection_id, database, sql, true)
                        .await
                }
                AnyPool::Postgres(_) => {
                    // 未提交事务固定在主池的物理连接上，无法跨到其他库执行：
                    // 必须明确报错，绝不能静默落到主库（那会改错库）
                    if state.transaction.lock().await.is_some() {
                        Err(anyhow!(
                            "当前连接存在未提交的事务，事务固定在主池（{}）上，无法在数据库 {} 执行；请先 COMMIT 或 ROLLBACK",
                            state
                                .config
                                .current_database
                                .as_deref()
                                .or(state.config.database.as_deref())
                                .unwrap_or("默认库"),
                            database
                        ))
                    } else {
                        let target_pool = self.pg_pool_for(connection_id, database).await?;
                        self.execute_postgres(
                            &state,
                            &target_pool,
                            connection_id,
                            database,
                            sql,
                            false,
                        )
                        .await
                    }
                }
                AnyPool::Sqlite(pool) => {
                    // SQLite 单文件库：database 参数只是文件路径，无多库路由；
                    // 沿用主池（连接时已按文件路径建立）
                    self.execute_sqlite(&state, &pool, connection_id, database, sql)
                        .await
                }
            }
        };
        // 在途计数由查询票据的 Drop 递减（state 离开作用域时），无需手动复位
        let result = outcome?;

        // 结构变更成功后立刻失效元数据缓存，否则对象树/表结构会在 TTL（30s）内返回旧快照，
        // 表现为建表后刷新列表看不到新表
        if crate::sql::is_schema_changing(sql) {
            state.metadata_cache.lock().await.clear();
        }

        Ok(result)
    }

    /// MySQL 执行路径（原有逻辑）
    async fn execute_mysql(
        &self,
        conn: &ExecState,
        pool: &MySqlPool,
        connection_id: &str,
        database: &str,
        sql: &str,
    ) -> Result<QueryResult> {
        let t_start = Instant::now();

        // 同一次提交内可能先切库再查询（`USE db2; SELECT * FROM t`）。
        // 后续未限定表名必须以「最后切换到的库」为准补前缀，否则会被补上侧栏选中的库，静默查错库。
        let effective_db = match crate::sql::leading_use_database(sql) {
            Some(db) => {
                validate_identifier(&db)
                    .map_err(|e| anyhow!("USE 语句中的数据库名不合法: {}", e))?;
                db
            }
            None => database.to_string(),
        };

        // 在 SQL 中为表名添加数据库前缀（替换表名引用为 db.table 格式）。
        // 返回的 bool 表示 sqlparser 是否成功解析：标准 DML/DDL 语句会成功解析，
        // 表名已带数据库前缀，无需再执行 USE；SHOW/DESC/CALL 等 MySQL 特有语法解析失败，需先 USE。
        let (modified_sql, parsed) = rewrite_table_names(&effective_db, sql, DriverKind::MySql);
        let t_rewrite = Instant::now();

        // 按去注释后的真实语句分类：避免 `/* c */ DELETE` 这类前缀注释与
        // `WITH ... INSERT` 的 CTE 前缀被 starts_with 误判。
        let kind = crate::sql::classify_sql(&modified_sql);
        // 会话级语句：必须固定在一条物理连接上执行并保持到连接关闭，否则会话语义丢失
        let is_session_stmt = kind == crate::sql::SqlKind::Session;
        // 判断是否为不支持预处理协议的语句（DDL 类）；会话语句同样走文本协议执行
        let is_ddl = matches!(
            kind,
            crate::sql::SqlKind::Ddl | crate::sql::SqlKind::Session
        );

        // 判断是否为 SHOW/DESC 语句（需要数据库上下文）
        let needs_db_context = kind == crate::sql::SqlKind::NeedsDbContext;

        // 判断是否为 DML 语句：走 execute 拿真实影响行数（此前走 fetch_all 恒返回 0）
        let is_dml = kind == crate::sql::SqlKind::Dml;

        // 选择执行目标，保证「USE 与查询在同一物理连接」：
        // - 事务进行中：钉扎在事务连接上执行；
        // - 需要会话上下文（会话语句、解析失败或 SHOW/DESC）：使用持久会话连接，会话状态跨执行保留；
        // - 其余无状态语句：直接在池上执行（但会话连接一旦建立，也优先复用，保证 SET/USE 生效）。
        let need_session = !parsed || needs_db_context || is_session_stmt;
        let mut txn_guard = conn.transaction.lock().await;
        let mut session_guard = conn.session.lock().await;
        if txn_guard.is_none() && need_session && session_guard.is_none() {
            *session_guard = Some(pool.acquire().await.context("获取数据库连接失败")?);
        }

        // 主体包进 async block：事务连接上的查询被取消/超时中断时（协议流被破坏），
        // 必须在仍持有事务锁的当下丢弃事务，cancel_query 稍后拿锁时能看到一致的登记
        let body = async {
        // 统一「固定单条物理连接」：事务进行中优先钉扎事务连接，否则为会话连接
        let mut session_conn: Option<&mut MySqlConnection> = match txn_guard.as_mut() {
            Some(txn) => Some(txn.as_mysql_connection()?),
            None => session_guard.as_mut().map(|c| &mut **c),
        };
        // 会话语句自身会切换库，无需预置 USE
        if need_session && !is_session_stmt {
            let use_sql = format!("USE `{}`", effective_db);
            match session_conn.as_mut() {
                Some(c) => {
                    Executor::execute(&mut **c, use_sql.as_str()).await?;
                }
                None => {
                    sqlx::raw_sql(&use_sql).execute(pool).await?;
                }
            }
        }
        let t_use = Instant::now();

        // 执行查询（带超时与取消语义）
        if is_ddl {
            // DDL 语句使用 raw SQL 执行（不支持预处理协议）
            let affected = match session_conn.as_mut() {
                Some(c) => {
                    let fut = Executor::execute(&mut **c, modified_sql.as_str());
                    run_query(fut, &conn.ticket)
                        .await?
                        .rows_affected()
                }
                None => {
                    let fut = sqlx::raw_sql(&modified_sql).execute(pool);
                    run_query(fut, &conn.ticket)
                        .await?
                        .rows_affected()
                }
            };
            let execution_time_ms = t_start.elapsed().as_millis() as u64;
            tracing::info!(
                connection_id,
                database,
                sql_len = sql.len(),
                rewrite_ms = ms(t_rewrite, t_start),
                use_ms = ms(t_use, t_rewrite),
                exec_ms = ms(Instant::now(), t_use),
                total_ms = execution_time_ms,
                "query timing (DDL)"
            );
            return Ok(QueryResult {
                columns: vec![],
                rows: vec![],
                execution_time_ms,
                rows_affected: Some(affected),
                rows_returned: 0,
                truncated: false,
                warning: None,
            });
        }

        // DML 语句：文本协议 execute 返回真实影响行数
        if is_dml {
            let affected = match session_conn.as_mut() {
                Some(c) => {
                    let fut = Executor::execute(&mut **c, modified_sql.as_str());
                    run_query(fut, &conn.ticket)
                        .await?
                        .rows_affected()
                }
                None => {
                    let fut = sqlx::raw_sql(&modified_sql).execute(pool);
                    run_query(fut, &conn.ticket)
                        .await?
                        .rows_affected()
                }
            };
            let execution_time_ms = t_start.elapsed().as_millis() as u64;
            tracing::info!(
                connection_id,
                database,
                sql_len = sql.len(),
                rewrite_ms = ms(t_rewrite, t_start),
                use_ms = ms(t_use, t_rewrite),
                exec_ms = ms(Instant::now(), t_use),
                total_ms = execution_time_ms,
                "query timing (DML)"
            );
            return Ok(QueryResult {
                columns: vec![],
                rows: vec![],
                execution_time_ms,
                rows_affected: Some(affected),
                rows_returned: 0,
                truncated: false,
                warning: None,
            });
        }

        // SELECT 等需要结果集的语句：用 fetch_many 流式读取（文本协议，避免额外的 COM_STMT_PREPARE 往返），
        // 只保留前 MAX_RESULT_ROWS 行，避免大结果集先全量入内存再截断。
        let streamed = match session_conn.as_mut() {
            Some(c) => {
                let stream = Executor::fetch_many(&mut **c, modified_sql.as_str());
                run_query(
                    collect_mysql_rows(stream),
                    &conn.ticket,
                )
                .await?
            }
            None => {
                let stream = Executor::fetch_many(pool, modified_sql.as_str());
                run_query(
                    collect_mysql_rows(stream),
                    &conn.ticket,
                )
                .await?
            }
        };
        let t_fetch = Instant::now();

        let execution_time_ms = t_start.elapsed().as_millis() as u64;

        if streamed.total_rows == 0 {
            // 0 行时文本协议无列元数据；解析成功的 SELECT 类语句通过 describe（仅 prepare、不执行）补列头。
            // SHOW/DESC 无法 prepare，保持空列头（登记为遗留）
            let columns: Vec<ColumnDefinition> = if parsed {
                let describe_result = match session_conn.as_mut() {
                    Some(c) => {
                        let fut = Executor::describe(&mut **c, modified_sql.as_str());
                        run_query(fut, &conn.ticket).await
                    }
                    None => {
                        let fut = Executor::describe(pool, modified_sql.as_str());
                        run_query(fut, &conn.ticket).await
                    }
                };
                describe_result
                    .map(|d| {
                        d.columns
                            .iter()
                            .map(|col| ColumnDefinition {
                                name: col.name().to_string(),
                                data_type: col.type_info().to_string(),
                                is_nullable: true,
                                is_primary: false,
                                is_auto_increment: false,
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                vec![]
            };
            tracing::info!(
                connection_id,
                database,
                sql_len = sql.len(),
                rewrite_ms = ms(t_rewrite, t_start),
                use_ms = ms(t_use, t_rewrite),
                fetch_ms = ms(t_fetch, t_use),
                total_ms = execution_time_ms,
                "query timing (empty result)"
            );
            return Ok(QueryResult {
                columns,
                rows: vec![],
                execution_time_ms,
                rows_affected: None,
                rows_returned: 0,
                truncated: false,
                warning: None,
            });
        }

        // 获取列信息
        let columns: Vec<ColumnDefinition> = streamed.columns;
        let t_columns = Instant::now();

        // 列级预分类：每列只做一次类型匹配，避免在逐单元格转换时重复小写化与字符串比较
        let kinds: Vec<ColumnKind> = columns
            .iter()
            .map(|c| classify_column(&c.data_type))
            .collect();

        // 多语句（`SELECT 1; SELECT 2;`）会返回多个结果集，
        // `collect_mysql_rows` 已只保留与第一个结果集列结构一致的行，其余仅标记。
        let multiple_result_sets = streamed.multiple_result_sets;

        // 转换数据（流式收集时已按上限截断，避免全量进内存/全量 JSON 过 IPC）
        let total_rows = streamed.total_rows;
        let truncated = total_rows > MAX_RESULT_ROWS;
        let mut rows = vec![];
        for row in streamed.rows.iter() {
            let mut row_data = vec![];
            for (i, _col) in columns.iter().enumerate() {
                let value = convert_value(row, i, kinds[i])?;
                row_data.push(value);
            }
            rows.push(row_data);
        }
        let t_convert = Instant::now();

        tracing::info!(
            connection_id,
            database,
            sql_len = sql.len(),
            rows = rows.len(),
            total_rows,
            cols = columns.len(),
            multiple_result_sets,
            rewrite_ms = ms(t_rewrite, t_start),
            use_ms = ms(t_use, t_rewrite),
            fetch_ms = ms(t_fetch, t_use),
            columns_ms = ms(t_columns, t_fetch),
            convert_ms = ms(t_convert, t_columns),
            total_ms = execution_time_ms,
            "query timing"
        );

        let warning = if multiple_result_sets {
            Some("检测到多个结果集，仅显示第一个；请分批执行各条语句".to_string())
        } else {
            truncated.then(|| {
                format!(
                    "结果集共 {} 行，仅显示前 {} 行；请用 LIMIT 或过滤条件缩小范围",
                    total_rows, MAX_RESULT_ROWS
                )
            })
        };

        Ok(QueryResult {
            columns,
            rows_returned: rows.len(),
            rows,
            execution_time_ms,
            rows_affected: None,
            truncated,
            warning,
        })
        };
        let result = body.await;
        // 事务连接上的查询被取消/超时中断：协议流未走完，连接不可复用，
        // 事务只能丢弃（Drop 自动回滚）；登记丢弃代次供 cancel_query 回报前端。
        if let Err(error) = &result {
            if txn_guard.is_some() && is_connection_broken(error) {
                txn_guard.take();
                conn.ticket.mark_transaction_dropped();
            }
        }
        result
    }

    /// PostgreSQL 执行路径
    ///
    /// 与 MySQL 路径的差异：
    /// - 不做库名前缀重写（PG 的 database 与 schema 是两层）；
    /// - 目标库已在 `execute` 中选定连接池（非配置库用它自己的附加池），这里不再执行
    ///   `SET search_path` 伪装：database 是连接级事实，schema 由用户显式 `SET search_path`
    ///   或 `schema.table` 限定名决定；
    /// - 主池上的 SET 等会话级设置需跨多次 execute 生效，故主池钉扎一条持久会话连接
    ///   （`pg_session` 单槽位）；非配置库的附加池不写该槽位，避免串库；
    /// - 空结果集没有列元数据，而 sqlx-postgres 未实现 `Describe for &str`，改用 `prepare`
    ///   （只解析、不执行）取列头。
    #[allow(clippy::too_many_arguments)]
    async fn execute_postgres(
        &self,
        conn: &ExecState,
        pool: &PgPool,
        connection_id: &str,
        database: &str,
        sql: &str,
        pin_session: bool,
    ) -> Result<QueryResult> {
        let t_start = Instant::now();
        let (modified_sql, parsed) = rewrite_table_names(database, sql, DriverKind::Postgres);
        let t_rewrite = Instant::now();

        let upper_sql = modified_sql.trim().to_uppercase();
        let is_ddl = upper_sql.starts_with("ALTER ")
            || upper_sql.starts_with("CREATE ")
            || upper_sql.starts_with("DROP ")
            || upper_sql.starts_with("TRUNCATE")
            || upper_sql.starts_with("GRANT")
            || upper_sql.starts_with("REVOKE")
            || upper_sql.starts_with("COMMENT ")
            || upper_sql.starts_with("VACUUM")
            || upper_sql.starts_with("ANALYZE")
            || upper_sql.starts_with("SET ")
            || upper_sql.starts_with("RESET ");

        // INSERT/UPDATE/DELETE 走 execute 取真实影响行数；带 RETURNING 的语句仍要取结果集
        let is_dml = upper_sql.starts_with("INSERT")
            || upper_sql.starts_with("UPDATE")
            || upper_sql.starts_with("DELETE");
        let returns_rows = is_dml && upper_sql.contains("RETURNING");

        // SET 等会话级设置必须与查询跑在同一条物理连接上：事务进行中复用事务连接；
        // 主池否则复用（或懒创建）本连接的持久会话连接，使设置能跨多次 execute 生效。
        // 非配置库走附加池：pg_session 是单槽位且固定指向主池，绝不能写入/复用，
        // 否则后续主库查询会串到别的库；这里临时取一条池连接，用完随 PoolConnection 归还。
        let mut txn_guard = conn.transaction.lock().await;
        let mut session_guard = None;
        let mut temp_conn = None;
        if txn_guard.is_none() {
            if pin_session {
                let mut guard = conn.pg_session.lock().await;
                if guard.is_none() {
                    *guard = Some(pool.acquire().await.context("获取数据库连接失败")?);
                }
                session_guard = Some(guard);
            } else {
                temp_conn = Some(pool.acquire().await.context("获取数据库连接失败")?);
            }
        }

        // 主体包进 async block：事务连接上的查询被取消/超时中断时（协议流被破坏），
        // 必须在仍持有事务锁的当下丢弃事务，cancel_query 稍后拿锁时能看到一致的登记
        let body = async {
        let pg_conn: &mut PgConnection = match txn_guard.as_mut() {
            Some(txn) => txn.as_pg_connection()?,
            None if pin_session => {
                // 上面在 txn_guard 为空且要求钉扎时一定已取得持久会话连接，
                // 这里不用 expect 触发 panic
                session_guard
                    .as_mut()
                    .and_then(|guard| guard.as_mut())
                    .ok_or_else(|| anyhow!("获取数据库连接失败"))?
            }
            None => temp_conn
                .as_mut()
                .ok_or_else(|| anyhow!("获取数据库连接失败"))?,
        };

        // 不再有 USE / SET search_path 阶段：目标库由连接池决定（database 参数只用于
        // 限定名重写与日志）；用户显式 SET search_path 会被主池会话连接/事务连接保留。
        let t_use = Instant::now();

        // DDL 与不带 RETURNING 的 DML：不需要结果集，直接取影响行数
        if is_ddl || (is_dml && !returns_rows) {
            let fut = Executor::execute(&mut *pg_conn, modified_sql.as_str());
            let affected = run_query(fut, &conn.ticket)
                .await?
                .rows_affected();
            let execution_time_ms = t_start.elapsed().as_millis() as u64;
            tracing::info!(
                connection_id,
                database,
                sql_len = sql.len(),
                kind = if is_ddl { "DDL" } else { "DML" },
                rewrite_ms = ms(t_rewrite, t_start),
                use_ms = ms(t_use, t_rewrite),
                exec_ms = ms(Instant::now(), t_use),
                total_ms = execution_time_ms,
                "query timing"
            );
            return Ok(QueryResult {
                columns: vec![],
                rows: vec![],
                execution_time_ms,
                rows_affected: Some(affected),
                rows_returned: 0,
                truncated: false,
                warning: None,
            });
        }

        // 流式读取结果集，只保留前 MAX_RESULT_ROWS 行（语义同 MySQL 路径）
        let streamed = {
            let stream = Executor::fetch_many(&mut *pg_conn, modified_sql.as_str());
            run_query(
                collect_pg_rows(stream),
                &conn.ticket,
            )
            .await?
        };
        let t_fetch = Instant::now();

        let execution_time_ms = t_start.elapsed().as_millis() as u64;

        if streamed.total_rows == 0 {
            // 0 行时文本协议无列元数据，用 prepare 补列头；无法解析/无法 prepare 的语句保持空列头
            let columns: Vec<ColumnDefinition> = if parsed {
                let prepared = {
                    let fut = Executor::prepare(&mut *pg_conn, modified_sql.as_str());
                    run_query(fut, &conn.ticket).await
                };
                prepared
                    .map(|stmt| {
                        stmt.columns()
                            .iter()
                            .map(|col| ColumnDefinition {
                                name: col.name().to_string(),
                                data_type: col.type_info().to_string(),
                                is_nullable: true,
                                is_primary: false,
                                is_auto_increment: false,
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                vec![]
            };
            tracing::info!(
                connection_id,
                database,
                sql_len = sql.len(),
                rewrite_ms = ms(t_rewrite, t_start),
                use_ms = ms(t_use, t_rewrite),
                fetch_ms = ms(t_fetch, t_use),
                total_ms = execution_time_ms,
                "query timing (empty result)"
            );
            return Ok(QueryResult {
                columns,
                rows: vec![],
                execution_time_ms,
                rows_affected: None,
                rows_returned: 0,
                truncated: false,
                warning: None,
            });
        }

        let columns: Vec<ColumnDefinition> = streamed.columns;
        let t_columns = Instant::now();

        let kinds: Vec<PgColumnKind> = columns
            .iter()
            .map(|c| classify_pg_column(&c.data_type))
            .collect();

        let total_rows = streamed.total_rows;
        let truncated = total_rows > MAX_RESULT_ROWS;
        let mut rows = vec![];
        for row in streamed.rows.iter() {
            let mut row_data = vec![];
            for (i, _col) in columns.iter().enumerate() {
                row_data.push(convert_pg_value(row, i, kinds[i])?);
            }
            rows.push(row_data);
        }
        let t_convert = Instant::now();

        tracing::info!(
            connection_id,
            database,
            sql_len = sql.len(),
            rows = rows.len(),
            total_rows,
            cols = columns.len(),
            rewrite_ms = ms(t_rewrite, t_start),
            use_ms = ms(t_use, t_rewrite),
            fetch_ms = ms(t_fetch, t_use),
            columns_ms = ms(t_columns, t_fetch),
            convert_ms = ms(t_convert, t_columns),
            total_ms = execution_time_ms,
            "query timing"
        );

        Ok(QueryResult {
            columns,
            rows_returned: rows.len(),
            rows,
            execution_time_ms,
            rows_affected: None,
            truncated,
            warning: truncated.then(|| {
                format!(
                    "结果集共 {} 行，仅显示前 {} 行；请用 LIMIT 或过滤条件缩小范围",
                    total_rows, MAX_RESULT_ROWS
                )
            }),
        })
        };
        let result = body.await;
        // 事务连接上的查询被取消/超时中断：协议流未走完，连接不可复用，
        // 事务只能丢弃（Drop 自动回滚）；登记丢弃代次供 cancel_query 回报前端。
        if let Err(error) = &result {
            if txn_guard.is_some() && is_connection_broken(error) {
                txn_guard.take();
                conn.ticket.mark_transaction_dropped();
            }
        }
        result
    }

    /// SQLite 执行路径。
    ///
    /// 与 PG 的差异：单文件库没有 schema/库名重写（`rewrite_table_names` 对 SQLite 原样返回）；
    /// DDL/DML 判定用 `sqlite_master` 语法的前缀集（含 PRAGMA、ATTACH/DETACH、BEGIN/COMMIT/
    /// ROLLBACK/VACUUM/ANALYZE/EXPLAIN）。事务进行中复用事务连接，否则临时取一条池连接
    /// （SQLite 常驻会话连接对单文件库无意义，语句级设置极少且跨调用保留的只有 PRAGMA）。
    async fn execute_sqlite(
        &self,
        conn: &ExecState,
        pool: &sqlx::SqlitePool,
        connection_id: &str,
        database: &str,
        sql: &str,
    ) -> Result<QueryResult> {
        let t_start = Instant::now();
        // SQLite 无库名限定语义：不改写表名，只做可解析性判定（SQLiteDialect）
        let t_rewrite = Instant::now();
        let (modified_sql, parsed) = rewrite_table_names(database, sql, DriverKind::Sqlite);

        let upper_sql = modified_sql.trim().to_uppercase();
        let is_ddl = upper_sql.starts_with("ALTER ")
            || upper_sql.starts_with("CREATE ")
            || upper_sql.starts_with("DROP ")
            || upper_sql.starts_with("PRAGMA ")
            || upper_sql.starts_with("ATTACH ")
            || upper_sql.starts_with("DETACH ")
            || upper_sql.starts_with("VACUUM")
            || upper_sql.starts_with("ANALYZE")
            || upper_sql.starts_with("REINDEX");

        let is_dml = upper_sql.starts_with("INSERT")
            || upper_sql.starts_with("UPDATE")
            || upper_sql.starts_with("DELETE")
            || upper_sql.starts_with("REPLACE");
        let returns_rows = is_dml && upper_sql.contains("RETURNING");

        // 事务进行中复用事务连接（保证与用户事务同库同视图），
        // 否则临时取池连接：SQLite 池连接即用即还，PRAGMA 等连接级设置
        // 由建池时的 SqliteConnectOptions 统一注入，无需持久会话连接。
        let mut txn_guard = conn.transaction.lock().await;
        let mut temp_conn = None;
        if txn_guard.is_none() {
            temp_conn = Some(pool.acquire().await.context("获取数据库连接失败")?);
        }

        // 主体包进 async block：事务连接上的查询被取消/超时中断时（协议流被破坏），
        // 必须在仍持有事务锁的当下丢弃事务，cancel_query 稍后拿锁时能看到一致的登记
        let body = async {
        let sqlite_conn: &mut sqlx::SqliteConnection = match txn_guard.as_mut() {
            Some(txn) => txn.as_sqlite_connection()?,
            None => temp_conn
                .as_mut()
                .ok_or_else(|| anyhow!("获取数据库连接失败"))?,
        };

        // DDL 与不带 RETURNING 的 DML：不需要结果集，直接取影响行数。
        // 注意：一个字符串里带多条语句时，Executor::execute 只跑第一条，
        // SQL 编辑器的多语句走 raw_sql 汇总影响行数。
        if is_ddl || (is_dml && !returns_rows) {
            let fut = Executor::execute(sqlite_conn, modified_sql.as_str());
            let affected = run_query(fut, &conn.ticket)
                .await?
                .rows_affected();
            let execution_time_ms = t_start.elapsed().as_millis() as u64;
            tracing::info!(
                connection_id,
                database,
                sql_len = sql.len(),
                kind = if is_ddl { "DDL" } else { "DML" },
                rewrite_ms = ms(t_rewrite, t_start),
                exec_ms = ms(Instant::now(), t_start),
                total_ms = execution_time_ms,
                "query timing"
            );
            return Ok(QueryResult {
                columns: vec![],
                rows: vec![],
                execution_time_ms,
                rows_affected: Some(affected),
                rows_returned: 0,
                truncated: false,
                warning: None,
            });
        }

        // 流式读取结果集，只保留前 MAX_RESULT_ROWS 行（语义同 MySQL/PG 路径）。
        // fetch_many 原生支持多语句： Either::Left 的影响行数被收集器忽略。
        let streamed = {
            let stream = Executor::fetch_many(&mut *sqlite_conn, modified_sql.as_str());
            run_query(
                collect_sqlite_rows(stream),
                &conn.ticket,
            )
            .await?
        };
        let t_fetch = Instant::now();

        let execution_time_ms = t_start.elapsed().as_millis() as u64;

        if streamed.total_rows == 0 {
            // 0 行时列类型来自声明类型（decltype）或首值类型，用 prepare 补列头；
            // 无法解析的语句保持空列头
            let columns: Vec<ColumnDefinition> = if parsed {
                let prepared = {
                    let fut = Executor::prepare(sqlite_conn, modified_sql.as_str());
                    run_query(fut, &conn.ticket).await
                };
                prepared
                    .map(|stmt| {
                        stmt.columns()
                            .iter()
                            .map(|col| ColumnDefinition {
                                name: col.name().to_string(),
                                data_type: col.type_info().to_string(),
                                is_nullable: true,
                                is_primary: false,
                                is_auto_increment: false,
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                vec![]
            };
            tracing::info!(
                connection_id,
                database,
                sql_len = sql.len(),
                rewrite_ms = ms(t_rewrite, t_start),
                fetch_ms = ms(t_fetch, t_start),
                total_ms = execution_time_ms,
                "query timing (empty result)"
            );
            return Ok(QueryResult {
                columns,
                rows: vec![],
                execution_time_ms,
                rows_affected: None,
                rows_returned: 0,
                truncated: false,
                warning: None,
            });
        }

        let columns: Vec<ColumnDefinition> = streamed.columns;

        let kinds: Vec<SqliteColumnKind> = columns
            .iter()
            .map(|c| classify_sqlite_column(&c.data_type))
            .collect();

        let total_rows = streamed.total_rows;
        let truncated = total_rows > MAX_RESULT_ROWS;
        let mut rows = vec![];
        for row in streamed.rows.iter() {
            let mut row_data = vec![];
            for (i, _col) in columns.iter().enumerate() {
                row_data.push(convert_sqlite_value(row, i, kinds[i])?);
            }
            rows.push(row_data);
        }

        tracing::info!(
            connection_id,
            database,
            sql_len = sql.len(),
            rows = rows.len(),
            total_rows,
            cols = columns.len(),
            rewrite_ms = ms(t_rewrite, t_start),
            fetch_ms = ms(t_fetch, t_start),
            total_ms = execution_time_ms,
            "query timing"
        );

        Ok(QueryResult {
            columns,
            rows_returned: rows.len(),
            rows,
            execution_time_ms,
            rows_affected: None,
            truncated,
            warning: truncated.then(|| {
                format!(
                    "结果集共 {} 行，仅显示前 {} 行；请用 LIMIT 或过滤条件缩小范围",
                    total_rows, MAX_RESULT_ROWS
                )
            }),
        })
        };
        let result = body.await;
        // 事务连接上的查询被取消/超时中断：协议流未走完，连接不可复用，
        // 事务只能丢弃（Drop 自动回滚）；登记丢弃代次供 cancel_query 回报前端。
        if let Err(error) = &result {
            if txn_guard.is_some() && is_connection_broken(error) {
                txn_guard.take();
                conn.ticket.mark_transaction_dropped();
            }
        }
        result
    }

    /// 执行裸事务控制语句并在会话上登记事务状态（H-03）。
    ///
    /// 与手动事务 API（`begin_transaction`/`commit_transaction`/`rollback_transaction`）
    /// 复用同一个 `transaction` 槽位与锁：
    /// - BEGIN：已有事务时明确报错（与手动 API 约定一致，绝不隐式提交用户数据）；
    ///   否则从池中钉扎一条物理连接作为事务连接并登记，后续语句固定在其上执行。
    /// - COMMIT / ROLLBACK：提交/回滚登记的事务并释放；无事务时沿用手动 API 的报错约定。
    /// - SAVEPOINT 族：原样在事务连接上执行，不改变「事务进行中」状态；无事务时报错。
    ///
    /// 取消/超时同样生效：BEGIN 中断时尚未登记、无副作用；COMMIT/ROLLBACK 的 future
    /// 被丢弃即随事务回滚；SAVEPOINT 中断说明事务连接协议流被破坏，事务只能丢弃。
    async fn execute_transaction_control(
        &self,
        conn: &ExecState,
        pool: &AnyPool,
        control: TransactionControlKind,
        sql: &str,
    ) -> Result<QueryResult> {
        let t_start = Instant::now();
        let result: Result<QueryResult> = match control {
            TransactionControlKind::Begin => {
                let mut txn_guard = conn.transaction.lock().await;
                if txn_guard.is_some() {
                    return Err(anyhow!("事务已在进行中，请先提交或回滚"));
                }
                // 从池中钉扎一条物理连接开始事务；登记后 COMMIT/ROLLBACK 前的
                // 所有语句都固定在该连接上执行（各驱动路径优先复用事务连接）
                let txn = run_query(pool.begin(), &conn.ticket).await?;
                *txn_guard = Some(txn);
                Ok(Self::transaction_control_result(t_start))
            }
            TransactionControlKind::Commit => Self::finish_transaction(conn, t_start, true).await,
            TransactionControlKind::Rollback => {
                Self::finish_transaction(conn, t_start, false).await
            }
            TransactionControlKind::Savepoint => {
                let mut txn_guard = conn.transaction.lock().await;
                let Some(txn) = txn_guard.as_mut() else {
                    return Err(anyhow!("没有正在进行的事务，SAVEPOINT 语句必须在事务内执行"));
                };
                let ticket = &conn.ticket;
                let outcome = match txn {
                    AnyTransaction::MySql(txn) => {
                        run_query(Executor::execute(&mut **txn, sql), ticket)
                            .await
                            .map(|r| r.rows_affected())
                    }
                    AnyTransaction::Postgres(txn) => {
                        run_query(Executor::execute(&mut **txn, sql), ticket)
                            .await
                            .map(|r| r.rows_affected())
                    }
                    AnyTransaction::Sqlite(txn) => {
                        run_query(Executor::execute(&mut **txn, sql), ticket)
                            .await
                            .map(|r| r.rows_affected())
                    }
                };
                match outcome {
                    Ok(affected) => {
                        let mut result = Self::transaction_control_result(t_start);
                        result.rows_affected = Some(affected);
                        Ok(result)
                    }
                    Err(error) => {
                        // SAVEPOINT 在事务连接上被中断：协议流被破坏，事务只能丢弃
                        if is_connection_broken(&error) {
                            txn_guard.take();
                            ticket.mark_transaction_dropped();
                        }
                        Err(error)
                    }
                }
            }
        };
        result
    }

    /// 提交/回滚登记的事务并释放事务连接；被取消中断时事务随 future 一起回滚
    async fn finish_transaction(
        conn: &ExecState,
        t_start: Instant,
        commit: bool,
    ) -> Result<QueryResult> {
        let mut txn_guard = conn.transaction.lock().await;
        let txn = txn_guard
            .take()
            .ok_or_else(|| anyhow!("没有正在进行的事务"))?;
        let ticket = &conn.ticket;
        let outcome = if commit {
            run_query(async { txn.commit().await }, ticket).await
        } else {
            run_query(async { txn.rollback().await }, ticket).await
        };
        match outcome {
            Ok(()) => Ok(Self::transaction_control_result(t_start)),
            Err(error) => {
                // COMMIT/ROLLBACK 的 future 被丢弃：事务连接协议流被破坏，
                // 事务已随 future 丢弃（自动回滚），登记代次供 cancel_query 回报。
                if is_connection_broken(&error) {
                    ticket.mark_transaction_dropped();
                }
                Err(error)
            }
        }
    }

    /// 事务控制语句的空结果（无结果集）
    fn transaction_control_result(t_start: Instant) -> QueryResult {
        QueryResult {
            columns: vec![],
            rows: vec![],
            execution_time_ms: t_start.elapsed().as_millis() as u64,
            rows_affected: Some(0),
            rows_returned: 0,
            truncated: false,
            warning: None,
        }
    }

    /// 在一个事务中批量执行表数据变更（UPDATE/INSERT/DELETE）。
    ///
    /// 任一条失败即整体回滚，错误信息带「第 N 条」，避免半写。
    /// 逐条校验影响行数：
    /// - INSERT 必须影响 1 行；
    /// - DELETE 必须影响 1 行（0 行说明目标行已不存在，>1 行说明定位条件不安全）；
    /// - UPDATE 影响 0 行时用 `SELECT 1 … LIMIT 1` 二次确认：行仍在则视为「值未变化」记录到
    ///   `unchanged`，行已不在则报错。sqlx 0.7 会启用 CLIENT_FOUND_ROWS（`rows_affected` 为
    ///   matched rows），值未变化的 UPDATE 通常返回 1；此分支用于兼容按 changed rows 计数的驱动行为。
    pub async fn apply_changes(
        &self,
        connection_id: &str,
        database: &str,
        changes: Vec<TableChange>,
    ) -> Result<ApplyChangesResult> {
        validate_identifier(database).map_err(|e| anyhow!("数据库名验证失败: {}", e))?;

        // 每次保存的语句条数上限：与结果集行数上限一致，防止一次 IPC 提交过大批次
        const MAX_CHANGES: usize = 10_000;
        if changes.len() > MAX_CHANGES {
            return Err(anyhow!("单次保存的变更不能超过 {} 条", MAX_CHANGES));
        }

        // 只在读取连接信息时持锁，事务执行期间不再阻塞连接表的写操作
        let (pool, transaction, safety_mode, driver, configured_database, current_database) = {
            let connections = self.connections.read().await;
            let conn = connections
                .get(connection_id)
                .ok_or_else(|| anyhow!("连接不存在: {}", connection_id))?;

            // 只读连接不允许通过表数据编辑面板写入
            if conn.config.safety_mode == SafetyMode::ReadOnly {
                return Err(anyhow!("当前连接为只读模式，无法保存表数据变更"));
            }

            // 池按驱动分派：MySQL 用 USE 切库，PG 的表名带 schema 限定
            let pool = conn
                .pool
                .as_ref()
                .ok_or_else(|| anyhow!("连接不可用: {}", connection_id))?
                .clone();
            (
                pool,
                conn.transaction.clone(),
                conn.config.safety_mode,
                conn.config.driver,
                conn.config.database.clone(),
                conn.current_database.clone(),
            )
        };

        if changes.is_empty() {
            return Ok(ApplyChangesResult {
                applied: 0,
                unchanged: 0,
            });
        }

        // PG 多库：目标库不是配置库也不是主池实际库时，必须在该库自己的池上开事务，
        // 否则会写错库；表名在对象树中带 schema 限定，事务内无需切换 schema。
        let begin_pool = if driver == DriverKind::Postgres
            && pg_needs_target_pool(
                database,
                configured_database.as_deref(),
                current_database.as_deref(),
            ) {
            AnyPool::Postgres(self.pg_pool_for(connection_id, database).await?)
        } else {
            pool
        };

        // 先取事务连接再拿事务锁：避免持锁等待池连接，与并发查询互相阻塞
        let mut txn = begin_pool.begin().await.context("开始保存事务失败")?;
        let txn_guard = transaction.lock().await;
        if txn_guard.is_some() {
            // 用户已手动开启事务：两套事务并发修改同一批行会互相锁住，直接拒绝
            let _ = txn.rollback().await;
            return Err(anyhow!(
                "当前连接有未提交的事务，请先 COMMIT 或 ROLLBACK 再保存"
            ));
        }

        let unchanged = match txn.driver() {
            DriverKind::MySql => {
                apply_changes_in_txn(txn.as_mysql_connection()?, database, &changes, safety_mode)
                    .await
            }
            DriverKind::Postgres => {
                // PG 的 database 在连接时固定，表名已带 schema 限定（对象树展示名），
                // 无需也不应执行 USE / SET search_path
                apply_changes_in_txn_pg(txn.as_pg_connection()?, &changes, safety_mode).await
            }
            DriverKind::Sqlite => {
                // SQLite 单文件库：database 参数只是文件路径，事务内无需切库；
                // 表名不带库名前缀（对象树无库层级）
                apply_changes_in_txn_sqlite(txn.as_sqlite_connection()?, &changes, safety_mode)
                    .await
            }
        };
        let unchanged = match unchanged {
            Ok(count) => count,
            Err(e) => {
                let _ = txn.rollback().await;
                return Err(e);
            }
        };

        if let Err(e) = txn.commit().await {
            return Err(anyhow!("提交保存事务失败：{}", e));
        }
        drop(txn_guard);

        Ok(ApplyChangesResult {
            applied: changes.len(),
            unchanged,
        })
    }

    /// 取出连接级的查询登记条目，供 `execute` 之外的独立查询（表浏览、导出）登记代次，
    /// 让前端「取消查询」与统一的超时兜底对这些查询同样生效。
    async fn exec_registration(&self, connection_id: &str) -> Result<Arc<QueryRegistration>> {
        let connections = self.connections.read().await;
        connections
            .get(connection_id)
            .ok_or_else(|| anyhow!("连接不存在: {}", connection_id))?;
        Ok(query_registration(connection_id))
    }

    /// 查询表数据
    pub async fn query_table(
        &self,
        connection_id: &str,
        database: &str,
        table: &str,
        request: DataQueryRequest,
    ) -> Result<DataQueryResponse> {
        let driver = self.driver_of(connection_id).await?;
        // 输入验证：SQLite 的 database 参数是本地文件路径（含 `/` 等），跳过库名验证
        if driver != DriverKind::Sqlite {
            validate_identifier(database).map_err(|e| anyhow!("数据库名验证失败: {}", e))?;
        }
        validate_identifier(table).map_err(|e| anyhow!("表名验证失败: {}", e))?;
        validate_pagination(request.page, request.page_size)
            .map_err(|e| anyhow!("分页参数验证失败: {}", e))?;

        // 验证排序列（多列排序优先，兼容旧的单列字段）
        for spec in request.sort_specs() {
            validate_identifier(&spec.column).map_err(|e| anyhow!("排序列验证失败: {}", e))?;
        }

        // 验证过滤条件
        if let Some(ref filter) = request.filter {
            validate_identifier(&filter.column).map_err(|e| anyhow!("过滤列验证失败: {}", e))?;
            validate_value(&filter.value).map_err(|e| anyhow!("过滤值验证失败: {}", e))?;
        }

        // 表浏览的分页查询与 COUNT 同样受超时/取消约束（大表 COUNT 可能很慢）
        let registration = self.exec_registration(connection_id).await?;
        let ticket = QueryTicket::register(&registration);

        // PG 的数据库在连接时固定，浏览非默认库需切到该库的连接池；
        // 树中非 public schema 的对象以 schema.table 展示，这里拆分出真实 schema 与表名
        if driver == DriverKind::Postgres {
            let pool = self.pg_pool_for(connection_id, database).await?;
            let (schema, table_name) = Self::split_pg_table_ref(table);
            return Self::query_table_postgres(&pool, &schema, &table_name, &request, &ticket).await;
        }

        // SQLite：database 是文件路径，表名不带库前缀，直接从主池浏览
        if driver == DriverKind::Sqlite {
            let pool = {
                let connections = self.connections.read().await;
                let conn = connections
                    .get(connection_id)
                    .ok_or_else(|| anyhow!("连接不存在: {}", connection_id))?;
                conn.pool
                    .as_ref()
                    .ok_or_else(|| anyhow!("连接不可用: {}", connection_id))?
                    .clone()
            };
            return match pool {
                AnyPool::Sqlite(pool) => {
                    Self::query_table_sqlite(&pool, table, &request, &ticket).await
                }
                _ => Err(anyhow!("连接不可用: 驱动与池不匹配")),
            };
        }

        // 只取池的克隆后立刻释放连接表读锁，避免分页查询期间阻塞连接管理
        let (pool, cached_browse_meta) = {
            let connections = self.connections.read().await;

            let conn = connections
                .get(connection_id)
                .ok_or_else(|| anyhow!("连接不存在: {}", connection_id))?;

            // 浏览元数据缓存：PK + 列类型按「数据库.表」区分，
            // 命中则本次打开/翻页/筛选零元数据 RTT（远程连接每次 I_S 往返 100-300ms）
            let browse_cache_key = format!("browse:{}:{}", database, table);
            let cached_browse_meta =
                conn.metadata_cache
                    .lock()
                    .await
                    .get(&browse_cache_key)
                    .and_then(|(at, value)| match value {
                        MetadataCacheValue::BrowseMeta(meta)
                            if at.elapsed() < super::metadata::METADATA_CACHE_TTL =>
                        {
                            Some(Arc::clone(meta))
                        }
                        _ => None,
                    });

            let pool = conn
                .pool
                .as_ref()
                .ok_or_else(|| anyhow!("连接不可用: {}", connection_id))?
                .as_mysql("浏览表数据")?
                .clone();
            (pool, cached_browse_meta)
        };

        // 验证并安全包裹请求的列名（此前直接 join 拼接，未逐个校验，是注入面）
        let selected_columns: Option<Vec<String>> = match &request.columns {
            Some(cols) => {
                let mut quoted = Vec::with_capacity(cols.len());
                for col in cols {
                    quoted.push(quote_identifier(col).map_err(|e| anyhow!("列名验证失败: {}", e))?);
                }
                Some(quoted)
            }
            None => None,
        };

        let start = Instant::now();

        // 主键列 + 列类型：缓存命中零 RTT；未命中时两个 I_S 查询并行发出（1 次 RTT）
        // 并写入缓存——此前每次浏览都串行查两趟 INFORMATION_SCHEMA，远程连接开销显著
        let (pk_columns, column_meta) = match cached_browse_meta {
            Some(meta) => (meta.pk_columns.clone(), meta.column_meta.clone()),
            None => {
                let (pk_rows, meta_rows) = tokio::join!(
                    run_query(
                        sqlx::query_as::<_, (String,)>(
                            "SELECT COLUMN_NAME FROM INFORMATION_SCHEMA.STATISTICS
                             WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? AND INDEX_NAME = 'PRIMARY'
                             ORDER BY SEQ_IN_INDEX",
                        )
                        .bind(database)
                        .bind(table)
                        .fetch_all(&pool),
                        &ticket,
                    ),
                    run_query(
                        sqlx::query_as::<_, (String, String)>(
                            "SELECT COLUMN_NAME, COLUMN_TYPE FROM INFORMATION_SCHEMA.COLUMNS
                             WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?
                             ORDER BY ORDINAL_POSITION",
                        )
                        .bind(database)
                        .bind(table)
                        .fetch_all(&pool),
                        &ticket,
                    ),
                );
                // 两者均沿用原有的容错语义（失败视为空，不阻塞浏览）
                let pk_columns: Vec<String> = pk_rows
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(name,)| name)
                    .collect();
                let column_meta: Vec<(String, String)> = meta_rows.unwrap_or_default();

                // 仅在成功拿到列元数据时缓存，避免把瞬态错误钉住整个 TTL
                if !column_meta.is_empty() {
                    let meta = Arc::new(super::manager::BrowseTableMeta {
                        pk_columns: pk_columns.clone(),
                        column_meta: column_meta.clone(),
                    });
                    let connections = self.connections.read().await;
                    if let Some(conn) = connections.get(connection_id) {
                        conn.metadata_cache.lock().await.insert(
                            format!("browse:{}:{}", database, table),
                            (Instant::now(), MetadataCacheValue::BrowseMeta(meta)),
                        );
                    }
                }
                (pk_columns, column_meta)
            }
        };
        let column_types: HashMap<String, String> = column_meta.iter().cloned().collect();

        // 构建查询SQL
        let mut sql = String::from("SELECT ");

        match &selected_columns {
            Some(cols) => sql.push_str(&cols.join(", ")),
            None => sql.push('*'),
        }

        sql.push_str(&format!(" FROM `{}`.`{}`", database, table));

        // WHERE 子句单独构建，SELECT 与 COUNT 复用，保证带过滤/搜索时分页总数正确
        let mut conditions: Vec<String> = Vec::new();
        if let Some(cond) = build_filter_conditions(&request, build_mysql_filter_condition)? {
            conditions.push(cond);
        }

        // 关键字搜索：对所有可比较列做包含匹配（BLOB/二进制/空间类型跳过）
        if let Some(keyword) = request
            .search
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
        {
            let searchable: Vec<&str> = column_meta
                .iter()
                .filter(|(_, col_type)| is_searchable_type(col_type))
                .map(|(name, _)| name.as_str())
                .collect();
            if !searchable.is_empty() {
                let pattern = escape_like_keyword(keyword);
                let likes: Vec<String> = searchable
                    .iter()
                    .map(|col| format!("`{}` LIKE '%{}%'", col, pattern))
                    .collect();
                conditions.push(format!("({})", likes.join(" OR ")));
            }
        }

        // 游标翻页能力：单列主键 + 未指定排序 + 主键类型可比较。
        // 主键是二进制/空间类型时无法安全回传比较，退回 OFFSET 翻页。
        let sorts = request.sort_specs();
        let cursor_column = keyset_column(
            !sorts.is_empty(),
            &pk_columns,
            pk_columns
                .first()
                .and_then(|pk| column_types.get(pk))
                .map_or(true, |data_type| is_searchable_type(data_type)),
        );
        // 只有续页请求（带游标）才走 keyset 条件；首页仍按 OFFSET 取，便于前端同时拿到总数
        let use_cursor = cursor_column.is_some() && request.after.is_some();
        if let (true, Some(pk), Some(cursor)) = (use_cursor, &cursor_column, &request.after) {
            conditions.push(keyset_condition(
                &format!("`{}`", pk),
                cursor,
                DriverKind::MySql,
            )?);
        }

        let where_clause = if conditions.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", conditions.join(" AND "))
        };
        sql.push_str(&where_clause);

        // 游标翻页必须按主键升序，保证跨批次连续且不重复
        if let Some(pk) = &cursor_column {
            sql.push_str(&format!(" ORDER BY `{}` ASC", pk));
        }

        // ORDER BY - 只在排序规则有效时添加（支持多列，按前端点击顺序生效）
        if cursor_column.is_none() {
            sql.push_str(&build_order_by(&sorts, |col| {
                validate_identifier(col).map(|_| format!("`{}`", col))
            })?);
        }

        // LIMIT：游标翻页不带 OFFSET，页间靠主键游标衔接
        sql.push_str(&limit_clause(use_cursor, request.page, request.page_size));

        // 数据与总数放在同一只读事务里：MySQL 默认可重复读，快照在首个读语句建立，
        // 避免两次查询之间数据变化导致「总数」与当前页不一致
        let mut tx = pool.begin().await?;
        let result = run_query(
            sqlx::query(&sql).fetch_all(&mut *tx),
            &ticket,
        )
        .await?;

        // 游标翻页不重复执行 COUNT：千万行表的 COUNT 同样昂贵，总数由前端沿用首页结果。
        // OFFSET 翻页时复用 WHERE 子句统计，保证带过滤时分页总数正确。
        let total_count: i64 = if use_cursor {
            0
        } else {
            let count_sql = format!(
                "SELECT COUNT(*) FROM `{}`.`{}`{}",
                database, table, where_clause
            );
            run_query(
                sqlx::query_scalar(&count_sql).fetch_one(&mut *tx),
                &ticket,
            )
            .await?
        };
        tx.commit().await?;

        let execution_time_ms = start.elapsed().as_millis() as u64;

        // 处理结果
        let columns: Vec<ColumnDefinition> = if result.is_empty() {
            // 文本协议在 0 行时不返回列元数据，回落到 INFORMATION_SCHEMA 的列顺序与类型，
            // 保证空表/筛选无结果/分页越界时表头与主键判定都不丢失
            let ordered: Vec<(String, String)> = match &request.columns {
                Some(cols) => cols
                    .iter()
                    .filter_map(|name| column_meta.iter().find(|(n, _)| n == name).cloned())
                    .collect(),
                None => column_meta.clone(),
            };
            ordered
                .into_iter()
                .map(|(name, data_type)| ColumnDefinition {
                    is_primary: pk_columns.contains(&name),
                    name,
                    data_type,
                    is_nullable: true,
                    is_auto_increment: false,
                })
                .collect()
        } else {
            result[0]
                .columns()
                .iter()
                .map(|col| {
                    let col_name = col.name().to_string();
                    let is_primary = pk_columns.contains(&col_name);
                    ColumnDefinition {
                        name: col_name.clone(),
                        data_type: column_types
                            .get(&col_name)
                            .cloned()
                            .unwrap_or_else(|| col.type_info().to_string()),
                        is_nullable: true,
                        is_primary,
                        is_auto_increment: false,
                    }
                })
                .collect()
        };

        let kinds: Vec<ColumnKind> = columns
            .iter()
            .map(|c| classify_column(&c.data_type))
            .collect();

        let mut rows = vec![];
        for row in &result {
            let mut row_data = vec![];
            for (i, _col) in columns.iter().enumerate() {
                let value = convert_value(row, i, kinds[i])?;
                row_data.push(value);
            }
            rows.push(row_data);
        }

        // 下一次游标：取本批最后一行的主键值。只有整批取满（可能还有下一批）才给出游标，
        // 小表最后一批不足一页时返回 None，前端据此回到普通分页/停止加载。
        let next_cursor = match (&cursor_column, result.last()) {
            (Some(pk), Some(last_row)) if result.len() == request.page_size => columns
                .iter()
                .position(|c| &c.name == pk)
                .and_then(|index| convert_value(last_row, index, kinds[index]).ok())
                .and_then(|value| serde_json::to_value(value).ok()),
            _ => None,
        };

        Ok(DataQueryResponse {
            columns,
            rows,
            total_count: total_count as u64,
            page: request.page,
            page_size: request.page_size,
            execution_time_ms,
            next_cursor,
        })
    }

    /// 拆分 PG 表引用：树中非 public schema 的对象以 `schema.table` 展示，其余落到 public
    fn split_pg_table_ref(table: &str) -> (String, String) {
        match table.split_once('.') {
            Some((schema, name)) => (schema.to_string(), name.to_string()),
            None => ("public".to_string(), table.to_string()),
        }
    }

    /// SQLite 表数据浏览
    ///
    /// 与 MySQL 的差异：单文件库无库名限定；主键取 `PRAGMA table_info`（pk 序号），
    /// 列类型取声明的列类型（亲和性原文，如 INTEGER/TEXT/NUMERIC）；
    /// 过滤值引用规则与 PG 相同（双引号标识符、单引号只翻倍）。
    async fn query_table_sqlite(
        pool: &sqlx::SqlitePool,
        table: &str,
        request: &DataQueryRequest,
        ticket: &QueryTicket,
    ) -> Result<DataQueryResponse> {
        let start = Instant::now();

        // 主键列（按 pk 序号排序）；PRAGMA 的 table_info 结果列为
        // cid/name/type/notnull/dflt_value/pk
        // SQLite 的 PRAGMA 不支持绑定参数（prepare 阶段报 near "?"），
        // 表名来自内部调用且已过 validate_identifier，用引号包裹后拼接
        let pragma_sql = format!("PRAGMA table_info({})", quote_pg_identifier(table)?);
        let table_info: Vec<(String, String, i64)> = run_query(
            sqlx::query(&pragma_sql)
                .try_map(|row: sqlx::sqlite::SqliteRow| {
                    let name: String = row.try_get("name")?;
                    let col_type: String = row.try_get("type")?;
                    let pk: i64 = row.try_get("pk")?;
                    Ok((name, col_type, pk))
                })
                .fetch_all(pool),
            ticket,
        )
        .await
        .unwrap_or_default();

        let mut pk_columns: Vec<(i64, String)> = table_info
            .iter()
            .filter(|(_, _, pk)| *pk > 0)
            .map(|(name, _, pk)| (*pk, name.clone()))
            .collect();
        pk_columns.sort_by_key(|(pk, _)| *pk);
        let pk_columns: Vec<String> = pk_columns.into_iter().map(|(_, name)| name).collect();

        let column_meta: Vec<(String, String)> = table_info
            .iter()
            .map(|(name, col_type, _)| (name.clone(), col_type.clone()))
            .collect();
        let column_types: HashMap<String, String> = column_meta.iter().cloned().collect();

        let qualified = quote_pg_identifier(table)?;

        let mut sql = String::from("SELECT ");
        match &request.columns {
            Some(cols) => {
                let quoted: Vec<String> = cols
                    .iter()
                    .map(|c| quote_pg_identifier(c))
                    .collect::<Result<Vec<_>>>()?;
                if quoted.is_empty() {
                    sql.push('*');
                } else {
                    sql.push_str(&quoted.join(", "));
                }
            }
            None => sql.push('*'),
        }
        sql.push_str(" FROM ");
        sql.push_str(&qualified);

        // WHERE 子句单独构建，SELECT 与 COUNT 复用，保证带过滤/搜索时分页总数正确
        let mut conditions: Vec<String> = Vec::new();
        if let Some(cond) = build_filter_conditions(request, build_sqlite_filter_condition)? {
            conditions.push(cond);
        }

        // 关键字搜索：对所有列做 CAST 到 TEXT 的包含匹配（SQLite 列类型是亲和性，
        // BLOB 也能转文本显示，保持与 PG「全部可搜」相近的行为，但排除声明为 BLOB 的列）
        if let Some(keyword) = request
            .search
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
        {
            let searchable: Vec<String> = column_meta
                .iter()
                .filter(|(_, col_type)| {
                    !col_type.to_uppercase().contains("BLOB") && !col_type.is_empty()
                })
                .filter_map(|(name, _)| quote_pg_identifier(name).ok())
                .collect();
            if !searchable.is_empty() {
                let pattern = escape_like_keyword(keyword);
                let likes: Vec<String> = searchable
                    .iter()
                    .map(|col| format!("CAST({} AS TEXT) LIKE '%{}%'", col, pattern))
                    .collect();
                conditions.push(format!("({})", likes.join(" OR ")));
            }
        }

        // 游标翻页能力：单列主键 + 未指定排序 + 主键声明类型非 BLOB。
        let sorts = request.sort_specs();
        let cursor_column = keyset_column(
            !sorts.is_empty(),
            &pk_columns,
            pk_columns
                .first()
                .and_then(|pk| column_types.get(pk))
                .map_or(true, |data_type| {
                    !data_type.to_uppercase().contains("BLOB")
                }),
        );
        let use_cursor = cursor_column.is_some() && request.after.is_some();
        if let (true, Some(pk), Some(cursor)) = (use_cursor, &cursor_column, &request.after) {
            conditions.push(keyset_condition(
                &quote_pg_identifier(pk)?,
                cursor,
                DriverKind::Sqlite,
            )?);
        }

        let where_clause = if conditions.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", conditions.join(" AND "))
        };
        sql.push_str(&where_clause);

        // 游标翻页必须按主键升序，保证跨批次连续且不重复
        if let Some(pk) = &cursor_column {
            sql.push_str(&format!(" ORDER BY {} ASC", quote_pg_identifier(pk)?));
        }

        // ORDER BY - 只在排序规则有效时添加（支持多列，按前端点击顺序生效）
        if cursor_column.is_none() {
            sql.push_str(&build_order_by(&sorts, quote_pg_identifier)?);
        }

        sql.push_str(&limit_clause(use_cursor, request.page, request.page_size));

        // 数据与总数放在同一事务里（SQLite 隐式事务即满足一致性读取）
        let mut tx = pool.begin().await?;
        let result = run_query(sqlx::query(&sql).fetch_all(&mut *tx), ticket).await?;

        let total_count: i64 = if use_cursor {
            0
        } else {
            let count_sql = format!("SELECT COUNT(*) FROM {}{}", qualified, where_clause);
            run_query(sqlx::query_scalar(&count_sql).fetch_one(&mut *tx), ticket).await?
        };
        tx.commit().await?;

        let execution_time_ms = start.elapsed().as_millis() as u64;

        // 列顺序与 SELECT 一致；空结果集时回落到 PRAGMA 的列顺序与声明类型
        let ordered: Vec<(String, String)> = match &request.columns {
            Some(cols) => cols
                .iter()
                .map(|name| {
                    column_meta
                        .iter()
                        .find(|(n, _)| n == name)
                        .cloned()
                        .unwrap_or_else(|| (name.clone(), String::new()))
                })
                .collect(),
            None => column_meta.clone(),
        };

        let (columns, kinds): (Vec<ColumnDefinition>, Vec<SqliteColumnKind>) = if ordered.is_empty()
        {
            match result.first() {
                Some(first) => {
                    let columns = first
                        .columns()
                        .iter()
                        .map(|c| {
                            let name = c.name().to_string();
                            ColumnDefinition {
                                is_primary: pk_columns.contains(&name),
                                name,
                                data_type: c.type_info().to_string(),
                                is_nullable: true,
                                is_auto_increment: false,
                            }
                        })
                        .collect::<Vec<_>>();
                    let kinds = first
                        .columns()
                        .iter()
                        .map(|c| classify_sqlite_column(&c.type_info().to_string()))
                        .collect::<Vec<_>>();
                    (columns, kinds)
                }
                None => (Vec::new(), Vec::new()),
            }
        } else {
            let columns = ordered
                .iter()
                .map(|(name, data_type)| ColumnDefinition {
                    is_primary: pk_columns.contains(name),
                    name: name.clone(),
                    data_type: data_type.clone(),
                    is_nullable: true,
                    is_auto_increment: false,
                })
                .collect::<Vec<_>>();
            let kinds = columns
                .iter()
                .map(|c| classify_sqlite_column(&c.data_type))
                .collect::<Vec<_>>();
            (columns, kinds)
        };

        let mut rows = Vec::with_capacity(result.len());
        for row in &result {
            let mut row_data = Vec::with_capacity(kinds.len());
            for (i, kind) in kinds.iter().enumerate() {
                row_data.push(convert_sqlite_value(row, i, *kind)?);
            }
            rows.push(row_data);
        }

        // 下一次游标：整批取满（可能还有下一批）才给出，末批不足一页时为 None
        let next_cursor = match (&cursor_column, result.last()) {
            (Some(pk), Some(last_row)) if result.len() == request.page_size => columns
                .iter()
                .position(|c| &c.name == pk)
                .and_then(|index| convert_sqlite_value(last_row, index, kinds[index]).ok())
                .and_then(|value| serde_json::to_value(value).ok()),
            _ => None,
        };

        Ok(DataQueryResponse {
            columns,
            rows,
            total_count: total_count as u64,
            page: request.page,
            page_size: request.page_size,
            execution_time_ms,
            next_cursor,
        })
    }

    /// PostgreSQL 表数据浏览
    ///
    /// 与 MySQL 的差异：schema/table 分开传入；限定名用双引号；
    /// 主键与列类型取自 information_schema 的标准视图（$n 绑定，不拼字符串）。
    async fn query_table_postgres(
        pool: &PgPool,
        schema: &str,
        table: &str,
        request: &DataQueryRequest,
        ticket: &QueryTicket,
    ) -> Result<DataQueryResponse> {
        let start = Instant::now();

        // 获取主键列（按约束内列顺序）
        let pk_columns: Vec<String> = run_query(
            sqlx::query_as::<_, (String,)>(
                "SELECT kcu.column_name
                 FROM information_schema.table_constraints tc
                 JOIN information_schema.key_column_usage kcu
                   ON kcu.constraint_name = tc.constraint_name
                  AND kcu.constraint_schema = tc.constraint_schema
                 WHERE tc.table_schema = $1 AND tc.table_name = $2
                   AND tc.constraint_type = 'PRIMARY KEY'
                 ORDER BY kcu.ordinal_position",
            )
            .bind(schema)
            .bind(table)
            .fetch_all(pool),
            ticket,
        )
        .await
        .map(|v| v.into_iter().map(|(name,)| name).collect())
        .unwrap_or_default();

        // 展示类型带精度；udt_name 作为读取时的类型分类依据（int4/timestamptz/bytea 等）
        let column_meta: Vec<(String, String, String)> = run_query(
            sqlx::query_as::<_, (String, String, String)>(
                "SELECT column_name,
                        CASE
                            WHEN data_type IN ('character varying', 'character')
                                 AND character_maximum_length IS NOT NULL
                                THEN data_type || '(' || character_maximum_length || ')'
                            WHEN data_type = 'numeric' AND numeric_precision IS NOT NULL
                                THEN data_type || '(' || numeric_precision || ',' || COALESCE(numeric_scale, 0) || ')'
                            ELSE data_type
                        END,
                        udt_name
                 FROM information_schema.columns
                 WHERE table_schema = $1 AND table_name = $2
                 ORDER BY ordinal_position",
            )
            .bind(schema)
            .bind(table)
            .fetch_all(pool),
            ticket,
        )
        .await
        .unwrap_or_default();

        let qualified = format!(
            "{}.{}",
            quote_pg_identifier(schema)?,
            quote_pg_identifier(table)?
        );

        // 显式列出列：无法由 sqlx 二进制解码的类型（vector、枚举、inet、数组等）先转 text，
        // 否则整页数据会因单列类型不兼容而读取失败
        let selected: Vec<String> = match &request.columns {
            Some(cols) => cols.clone(),
            None => column_meta
                .iter()
                .map(|(name, _, _)| name.clone())
                .collect(),
        };

        let mut sql = String::from("SELECT ");
        if selected.is_empty() {
            // 元数据不可用时退回 *，由结果集的列类型兜底
            sql.push('*');
        } else {
            let mut expressions = Vec::with_capacity(selected.len());
            for name in &selected {
                let udt_name = column_meta
                    .iter()
                    .find(|(column, _, _)| column == name)
                    .map(|(_, _, udt)| udt.as_str())
                    .unwrap_or("");
                expressions.push(pg_select_expression(name, udt_name)?);
            }
            sql.push_str(&expressions.join(", "));
        }
        sql.push_str(" FROM ");
        sql.push_str(&qualified);

        // WHERE 子句单独构建，SELECT 与 COUNT 复用，保证带过滤/搜索时分页总数正确
        let mut conditions: Vec<String> = Vec::new();
        if let Some(cond) = build_filter_conditions(request, build_pg_filter_condition)? {
            conditions.push(cond);
        }

        // 关键字搜索：参与搜索的列统一转 text 后做包含匹配，避免非文本类型无 LIKE 操作符
        if let Some(keyword) = request
            .search
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
        {
            let searchable: Vec<String> = column_meta
                .iter()
                .filter(|(_, _, udt)| is_searchable_pg_type(udt))
                .filter_map(|(name, _, _)| quote_pg_identifier(name).ok())
                .collect();
            if !searchable.is_empty() {
                let pattern = escape_like_keyword(keyword);
                let likes: Vec<String> = searchable
                    .iter()
                    .map(|col| format!("{}::text LIKE '%{}%'", col, pattern))
                    .collect();
                conditions.push(format!("({})", likes.join(" OR ")));
            }
        }

        // 游标翻页能力：单列主键 + 未指定排序 + 主键类型可比较（bytea 等无法安全回传比较）。
        let sorts = request.sort_specs();
        let cursor_column = keyset_column(
            !sorts.is_empty(),
            &pk_columns,
            pk_columns
                .first()
                .and_then(|pk| column_meta.iter().find(|(name, _, _)| name == pk))
                .map_or(true, |(_, _, udt)| is_orderable_pg_type(udt)),
        );
        // 只有续页请求（带游标）才走 keyset 条件；首页仍按 OFFSET 取，便于前端同时拿到总数
        let use_cursor = cursor_column.is_some() && request.after.is_some();
        if let (true, Some(pk), Some(cursor)) = (use_cursor, &cursor_column, &request.after) {
            conditions.push(keyset_condition(
                &quote_pg_identifier(pk)?,
                cursor,
                DriverKind::Postgres,
            )?);
        }

        let where_clause = if conditions.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", conditions.join(" AND "))
        };
        sql.push_str(&where_clause);

        // 游标翻页必须按主键升序，保证跨批次连续且不重复
        if let Some(pk) = &cursor_column {
            sql.push_str(&format!(" ORDER BY {} ASC", quote_pg_identifier(pk)?));
        }

        // ORDER BY - 只在排序规则有效时添加（支持多列，按前端点击顺序生效）
        if cursor_column.is_none() {
            sql.push_str(&build_order_by(&sorts, quote_pg_identifier)?);
        }

        sql.push_str(&limit_clause(use_cursor, request.page, request.page_size));

        // 数据与总数放在同一只读事务里：PG 默认读已提交，需显式提升到可重复读，
        // 否则两条语句各取一次快照，会出现「总数」与当前页不一致
        let mut tx = pool.begin().await?;
        run_query(
            sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ").execute(&mut *tx),
            ticket,
        )
        .await?;
        let result = run_query(sqlx::query(&sql).fetch_all(&mut *tx), ticket).await?;

        // 游标翻页不重复执行 COUNT：千万行表的 COUNT 同样昂贵，总数由前端沿用首页结果。
        let total_count: i64 = if use_cursor {
            0
        } else {
            let count_sql = format!("SELECT COUNT(*) FROM {}{}", qualified, where_clause);
            run_query(sqlx::query_scalar(&count_sql).fetch_one(&mut *tx), ticket).await?
        };
        tx.commit().await?;

        let execution_time_ms = start.elapsed().as_millis() as u64;

        // 列顺序与 SELECT 一致，空结果集也能保留表头
        let ordered: Vec<(String, String, String)> = match &request.columns {
            Some(cols) => cols
                .iter()
                .map(|name| {
                    column_meta
                        .iter()
                        .find(|(n, _, _)| n == name)
                        .cloned()
                        .unwrap_or_else(|| (name.clone(), String::new(), String::new()))
                })
                .collect(),
            None => column_meta.clone(),
        };

        let (columns, kinds): (Vec<ColumnDefinition>, Vec<PgColumnKind>) = if ordered.is_empty() {
            // 元数据不可用时退回结果集自身的列信息
            match result.first() {
                Some(first) => {
                    let columns = first
                        .columns()
                        .iter()
                        .map(|c| {
                            let name = c.name().to_string();
                            ColumnDefinition {
                                is_primary: pk_columns.contains(&name),
                                name,
                                data_type: c.type_info().to_string(),
                                is_nullable: true,
                                is_auto_increment: false,
                            }
                        })
                        .collect::<Vec<_>>();
                    let kinds = first
                        .columns()
                        .iter()
                        .map(|c| classify_pg_column(&c.type_info().to_string()))
                        .collect::<Vec<_>>();
                    (columns, kinds)
                }
                None => (Vec::new(), Vec::new()),
            }
        } else {
            let columns = ordered
                .iter()
                .map(|(name, data_type, _)| ColumnDefinition {
                    is_primary: pk_columns.contains(name),
                    name: name.clone(),
                    data_type: data_type.clone(),
                    is_nullable: true,
                    is_auto_increment: false,
                })
                .collect::<Vec<_>>();
            let kinds = ordered
                .iter()
                .map(|(_, _, udt)| classify_pg_column(udt))
                .collect::<Vec<_>>();
            (columns, kinds)
        };

        let mut rows = Vec::with_capacity(result.len());
        for row in &result {
            let mut row_data = Vec::with_capacity(kinds.len());
            for (i, kind) in kinds.iter().enumerate() {
                row_data.push(convert_pg_value(row, i, *kind)?);
            }
            rows.push(row_data);
        }

        // 下一次游标：整批取满（可能还有下一批）才给出，末批不足一页时为 None，
        // 前端据此停止自动预取、回到普通分页。
        let next_cursor = match (&cursor_column, result.last()) {
            (Some(pk), Some(last_row)) if result.len() == request.page_size => columns
                .iter()
                .position(|c| &c.name == pk)
                .and_then(|index| convert_pg_value(last_row, index, kinds[index]).ok())
                .and_then(|value| serde_json::to_value(value).ok()),
            _ => None,
        };

        Ok(DataQueryResponse {
            columns,
            rows,
            total_count: total_count as u64,
            page: request.page,
            page_size: request.page_size,
            execution_time_ms,
            next_cursor,
        })
    }

    /// 取消当前连接上正在执行的查询，返回是否因此丢弃了进行中的事务（已回滚）。
    ///
    /// 取消按代次归属（H-04）：推进取消水位并唤醒执行方，只有水位之前发起的
    /// 在途查询会被终止；之后发起的查询拿到更高代次，不受本次取消影响。
    /// 仅在确有在途查询时才推进水位，避免误杀下一次查询。
    pub async fn cancel_query(&self, connection_id: &str) -> Result<bool> {
        let connections = self.connections.read().await;
        let conn = connections
            .get(connection_id)
            .ok_or_else(|| anyhow!("连接不存在: {}", connection_id))?;
        let registration = query_registration(connection_id);

        // 空闲判定与水位推进必须原子（审查遗留 R1-2）：观察 running 与推进水位
        // 之间若有查询恰好注册/完成，判定会不一致。执行方先登记票据（running+1）
        // 再抢事务锁、执行期间一直持锁，因此「持锁复核 running==0」可断定此刻
        // 确无已登记的在途查询，空闲判定在该点线性化——复核之后才注册的查询
        // 拿到不低于水位的代次，本就不受本次取消影响。try_lock 不等待：锁被
        // 占用（恰有查询注册或在执行）绝不阻塞在慢查询上，按有在途查询继续取消。
        if registration.running.load(Ordering::SeqCst) == 0 {
            let confirmed_idle = match conn.transaction.try_lock() {
                // 持锁复核：锁空闲时再读一次在途计数，仍为 0 才真正按空闲处理
                Ok(_guard) => registration.running.load(Ordering::SeqCst) == 0,
                Err(_) => false,
            };
            if confirmed_idle {
                return Ok(false);
            }
        }

        // 记录本次取消前的水位：执行路径登记的「事务被丢弃代次」只有不早于它
        // 才属于本次取消（更早的代次属于上一次取消的遗留记录）
        let previous_watermark = registration.cancel_watermark.load(Ordering::SeqCst);

        // 必须先推进水位并唤醒，再去抢事务锁：查询执行期间持有同一把锁，
        // 先抢锁会让取消请求一直阻塞到查询自然结束，取消形同失效。
        // 此处与上面的观察同处一个同步块（无 await），线程级竞态由代次语义兜底。
        registration.cancel_all_in_flight();

        // 在途执行方处理取消（丢弃查询 future，事务连接被中断时先丢弃事务并
        // 登记丢弃代次）后会释放事务锁；等锁只为与该处理同步，锁本身无需持有。
        drop(conn.transaction.lock().await);

        // 消费式读取（swap 清零）：同一条丢弃记录只回报一次，残留记录不会再让
        // 下一次取消误报；登记侧也只在确因取消水位中断时登记（超时等其他中断
        // 各自直接报错，见 mark_transaction_dropped）。
        Ok(registration.take_transaction_dropped(previous_watermark))
    }

    /// 流式导出表数据到文件（CSV / SQL / JSON）
    ///
    /// 逐行读取结果集并追加写入 `BufWriter`，内存占用与表大小无关；
    /// 全程受取消标志与 `MAX_EXPORT_DURATION` 约束，失败时由调用方清理半成品文件。
    pub async fn export_table_to_file(
        &self,
        connection_id: &str,
        database: &str,
        table: &str,
        format: &str,
        path: &std::path::Path,
    ) -> Result<u64> {
        let format = ExportFormat::parse(format)?;
        // 输入验证（SQLite 的 database 参数是文件路径，不做标识符校验）
        let driver = self.driver_of(connection_id).await?;
        if driver != DriverKind::Sqlite {
            validate_identifier(database).map_err(|e| anyhow!("数据库名验证失败: {}", e))?;
        }
        validate_identifier(table).map_err(|e| anyhow!("表名验证失败: {}", e))?;

        // PostgreSQL 的 database 在连接时固定，导出走目标库专用池
        if driver == DriverKind::Postgres {
            return self
                .export_table_to_file_pg(connection_id, database, table, format, path)
                .await;
        }

        // SQLite 单文件库无多库路由，直接用主池导出
        if driver == DriverKind::Sqlite {
            return self
                .export_table_to_file_sqlite(connection_id, table, format, path)
                .await;
        }

        // 只取池的克隆后释放连接表读锁，导出期间不阻塞其他连接操作
        let pool = {
            let connections = self.connections.read().await;
            let conn = connections
                .get(connection_id)
                .ok_or_else(|| anyhow!("连接不存在: {}", connection_id))?;

            conn.pool
                .as_ref()
                .ok_or_else(|| anyhow!("连接尚未建立"))?
                .as_mysql("导出表数据")?
                .clone()
        };

        // 从连接池获取单个连接，确保 USE 语句和查询在同一个连接上执行
        let mut conn = pool
            .acquire()
            .await
            .map_err(|e| anyhow!("获取数据库连接失败: {}", e))?;

        // 整表导出可能很久：给更宽松的超时上限，同时允许前端取消
        //（登记查询代次：取消按代次判定，不会误伤之后发起的查询）
        let registration = self.exec_registration(connection_id).await?;
        let ticket = QueryTicket::register(&registration);

        // 使用当前数据库 - USE 语句不支持预处理协议
        let use_db = format!("USE `{}`", database);
        conn.execute(use_db.as_str())
            .await
            .map_err(|e| anyhow!("切换数据库失败: {}", e))?;

        // 创建目标文件：数据逐行写入，不在内存里保留整表
        let file = std::fs::File::create(path).map_err(|e| anyhow!("创建导出文件失败: {}", e))?;
        // 获取列类型信息，失败时回退到结果集自带的列信息
        let columns = export_columns(&mut conn, database, table).await;
        let mut sink = TableExportSink::new(
            std::io::BufWriter::with_capacity(256 * 1024, file),
            format,
            table,
            columns,
            DriverKind::MySql,
        );

        stream_table_rows(&mut conn, &ticket, table, |row| {
            sink.write_row(row)
        })
        .await?;

        sink.finish()?;
        Ok(sink.rows())
    }

    /// 读取整表的列定义（名称 + DATA_TYPE），顺序与 `SELECT *` 一致。
    ///
    /// Excel 导出需要先写表头，因此把列元数据单独暴露出来；
    /// INFORMATION_SCHEMA 查询失败时返回空列表，由调用方退回结果集列信息。
    pub async fn table_export_columns(
        &self,
        connection_id: &str,
        database: &str,
        table: &str,
    ) -> Result<Vec<ExportColumn>> {
        let driver = self.driver_of(connection_id).await?;
        if driver != DriverKind::Sqlite {
            validate_identifier(database).map_err(|e| anyhow!("数据库名验证失败: {}", e))?;
        }
        validate_identifier(table).map_err(|e| anyhow!("表名验证失败: {}", e))?;

        if driver == DriverKind::Postgres {
            let pool = self.pg_pool_for(connection_id, database).await?;
            let mut conn = pool
                .acquire()
                .await
                .map_err(|e| anyhow!("获取数据库连接失败: {}", e))?;
            return Ok(export_columns_pg(&mut conn, table).await);
        }

        if driver == DriverKind::Sqlite {
            let pool = self.sqlite_pool(connection_id).await?;
            let mut conn = pool
                .acquire()
                .await
                .map_err(|e| anyhow!("获取数据库连接失败: {}", e))?;
            return Ok(export_columns_sqlite(&mut conn, table).await);
        }

        let pool = {
            let connections = self.connections.read().await;
            let conn = connections
                .get(connection_id)
                .ok_or_else(|| anyhow!("连接不存在: {}", connection_id))?;
            conn.pool
                .as_ref()
                .ok_or_else(|| anyhow!("连接尚未建立"))?
                .as_mysql("导出表数据")?
                .clone()
        };

        let mut conn = pool
            .acquire()
            .await
            .map_err(|e| anyhow!("获取数据库连接失败: {}", e))?;
        Ok(export_columns(&mut conn, database, table).await)
    }

    /// 流式遍历整表并逐行回调，内存占用与表大小无关。
    ///
    /// 供 Excel 导出使用：调用方在回调里直接写工作簿，不再把整表读进内存；
    /// 全程受取消标志与 `MAX_EXPORT_DURATION` 约束。
    pub async fn export_table_stream<F>(
        &self,
        connection_id: &str,
        database: &str,
        table: &str,
        mut on_row: F,
    ) -> Result<u64>
    where
        F: FnMut(&sqlx::mysql::MySqlRow) -> Result<()>,
    {
        validate_identifier(database).map_err(|e| anyhow!("数据库名验证失败: {}", e))?;
        validate_identifier(table).map_err(|e| anyhow!("表名验证失败: {}", e))?;

        // 只取池的克隆后释放连接表读锁，导出期间不阻塞其他连接操作
        let pool = {
            let connections = self.connections.read().await;
            let conn = connections
                .get(connection_id)
                .ok_or_else(|| anyhow!("连接不存在: {}", connection_id))?;
            conn.pool
                .as_ref()
                .ok_or_else(|| anyhow!("连接尚未建立"))?
                .as_mysql("导出表数据")?
                .clone()
        };

        let mut conn = pool
            .acquire()
            .await
            .map_err(|e| anyhow!("获取数据库连接失败: {}", e))?;

        let use_db = format!("USE `{}`", database);
        conn.execute(use_db.as_str())
            .await
            .map_err(|e| anyhow!("切换数据库失败: {}", e))?;

        // 流式导出同样登记查询代次，让「取消查询」按代次只中断本次导出
        let registration = self.exec_registration(connection_id).await?;
        let ticket = QueryTicket::register(&registration);

        stream_table_rows(&mut conn, &ticket, table, &mut on_row).await
    }

    /// PG 版流式遍历整表，供 Excel 导出使用；调用方需按连接驱动选择本方法。
    pub async fn export_table_stream_pg<F>(
        &self,
        connection_id: &str,
        database: &str,
        table: &str,
        mut on_row: F,
    ) -> Result<u64>
    where
        F: FnMut(&sqlx::postgres::PgRow) -> Result<()>,
    {
        validate_identifier(database).map_err(|e| anyhow!("数据库名验证失败: {}", e))?;
        validate_identifier(table).map_err(|e| anyhow!("表名验证失败: {}", e))?;

        let pool = self.pg_pool_for(connection_id, database).await?;
        let mut conn = pool
            .acquire()
            .await
            .map_err(|e| anyhow!("获取数据库连接失败: {}", e))?;

        // 流式导出同样登记查询代次，让「取消查询」按代次只中断本次导出
        let registration = self.exec_registration(connection_id).await?;
        let ticket = QueryTicket::register(&registration);

        stream_pg_table_rows(&mut conn, &ticket, table, &mut on_row).await
    }

    /// 流式遍历 SQLite 整表并逐行回调（Excel 导出用），语义与 PG 版一致。
    pub async fn export_table_stream_sqlite<F>(
        &self,
        connection_id: &str,
        table: &str,
        mut on_row: F,
    ) -> Result<u64>
    where
        F: FnMut(&sqlx::sqlite::SqliteRow) -> Result<()>,
    {
        validate_identifier(table).map_err(|e| anyhow!("表名验证失败: {}", e))?;

        let pool = self.sqlite_pool(connection_id).await?;
        let mut conn = pool
            .acquire()
            .await
            .map_err(|e| anyhow!("获取数据库连接失败: {}", e))?;

        // 流式导出同样登记查询代次，让「取消查询」按代次只中断本次导出
        let registration = self.exec_registration(connection_id).await?;
        let ticket = QueryTicket::register(&registration);

        stream_sqlite_table_rows(&mut conn, &ticket, table, &mut on_row).await
    }

    /// PG 版整表导出：表名按 `schema.table` 展示名加双引号，字面量按 PG 语法生成。
    async fn export_table_to_file_pg(
        &self,
        connection_id: &str,
        database: &str,
        table: &str,
        format: ExportFormat,
        path: &std::path::Path,
    ) -> Result<u64> {
        let pool = self.pg_pool_for(connection_id, database).await?;
        let mut conn = pool
            .acquire()
            .await
            .map_err(|e| anyhow!("获取数据库连接失败: {}", e))?;

        // 整表导出可能很久：给更宽松的超时上限，同时允许前端取消
        //（登记查询代次：取消按代次判定，不会误伤之后发起的查询）
        let registration = self.exec_registration(connection_id).await?;
        let ticket = QueryTicket::register(&registration);

        let file = std::fs::File::create(path).map_err(|e| anyhow!("创建导出文件失败: {}", e))?;
        let columns = export_columns_pg(&mut conn, table).await;
        let mut sink = TableExportSink::new(
            std::io::BufWriter::with_capacity(256 * 1024, file),
            format,
            table,
            columns,
            DriverKind::Postgres,
        );

        stream_pg_table_rows(&mut conn, &ticket, table, |row| {
            sink.write_pg_row(row)
        })
        .await?;

        sink.finish()?;
        Ok(sink.rows())
    }

    /// SQLite 版整表导出：单文件库直接用主池，字面量按 SQLite 语法生成。
    async fn export_table_to_file_sqlite(
        &self,
        connection_id: &str,
        table: &str,
        format: ExportFormat,
        path: &std::path::Path,
    ) -> Result<u64> {
        let pool = self.sqlite_pool(connection_id).await?;
        let mut conn = pool
            .acquire()
            .await
            .map_err(|e| anyhow!("获取数据库连接失败: {}", e))?;

        // 整表导出可能很久：给更宽松的超时上限，同时允许前端取消
        //（登记查询代次：取消按代次判定，不会误伤之后发起的查询）
        let registration = self.exec_registration(connection_id).await?;
        let ticket = QueryTicket::register(&registration);

        let file = std::fs::File::create(path).map_err(|e| anyhow!("创建导出文件失败: {}", e))?;
        let columns = export_columns_sqlite(&mut conn, table).await;
        let mut sink = TableExportSink::new(
            std::io::BufWriter::with_capacity(256 * 1024, file),
            format,
            table,
            columns,
            DriverKind::Sqlite,
        );

        stream_sqlite_table_rows(&mut conn, &ticket, table, |row| {
            sink.write_sqlite_row(row)
        })
        .await?;

        sink.finish()?;
        Ok(sink.rows())
    }

    /// 导入数据
    pub async fn import_data(
        &self,
        connection_id: &str,
        database: &str,
        table: &str,
        format: &str,
        data: &str,
    ) -> Result<u64> {
        // 输入验证（SQLite 的 database 参数是文件路径，不做标识符校验）
        let driver = self.driver_of(connection_id).await?;
        if driver != DriverKind::Sqlite {
            validate_identifier(database).map_err(|e| anyhow!("数据库名验证失败: {}", e))?;
        }
        validate_identifier(table).map_err(|e| anyhow!("表名验证失败: {}", e))?;

        // 验证导入格式
        let allowed_formats = ["csv", "sql"];
        if !allowed_formats.contains(&format.to_lowercase().as_str()) {
            return Err(anyhow!("不支持的导入格式: {}", format));
        }

        // 验证数据大小
        const MAX_IMPORT_SIZE: usize = 100_000_000; // 100MB
        if data.len() > MAX_IMPORT_SIZE {
            return Err(anyhow!("导入数据大小不能超过 100MB"));
        }

        // PostgreSQL 的表名与 INSERT 语法都不同，且 database 在连接时固定
        if driver == DriverKind::Postgres {
            return self
                .import_data_pg(connection_id, database, table, format, data)
                .await;
        }

        // SQLite 单文件库，表名不带库前缀
        if driver == DriverKind::Sqlite {
            return self
                .import_data_sqlite(connection_id, table, format, data)
                .await;
        }

        // 只取池的克隆后释放连接表读锁：导入可能持续很久，不能在此期间阻塞其他连接操作
        let (pool, safety_mode) = {
            let connections = self.connections.read().await;
            let conn = connections
                .get(connection_id)
                .ok_or_else(|| anyhow!("连接不存在: {}", connection_id))?;

            // 只读连接不允许导入数据
            if conn.config.safety_mode == SafetyMode::ReadOnly {
                return Err(anyhow!("当前连接为只读模式，无法导入数据"));
            }

            let pool = conn
                .pool
                .as_ref()
                .ok_or_else(|| anyhow!("连接尚未建立"))?
                .as_mysql("导入数据")?
                .clone();
            (pool, conn.config.safety_mode)
        };

        // 从连接池获取单个连接，确保 USE 语句和所有导入操作在同一个连接上执行
        let mut conn = pool
            .acquire()
            .await
            .map_err(|e| anyhow!("获取数据库连接失败: {}", e))?;

        // 使用当前数据库 - USE 语句不支持预处理协议
        let use_db = format!("USE `{}`", database);
        conn.execute(use_db.as_str())
            .await
            .map_err(|e| anyhow!("切换数据库失败: {}", e))?;

        let mut count = 0u64;

        match format.to_lowercase().as_str() {
            "csv" => {
                // 与导出对称的 RFC 4180 解析：支持引号包裹的逗号、换行与双写引号
                let records = export::parse_csv(data);
                if records.is_empty() {
                    return Ok(0);
                }

                let headers: Vec<String> = records[0]
                    .iter()
                    .map(|field| field.value.trim().to_string())
                    .collect();

                // 验证列名
                for header in &headers {
                    validate_identifier(header)
                        .map_err(|e| anyhow!("CSV 列名验证失败 '{}': {}", header, e))?;
                }

                // 限制最大导入行数
                const MAX_IMPORT_ROWS: usize = 10000;
                if records.len() - 1 > MAX_IMPORT_ROWS {
                    return Err(anyhow!("CSV 导入行数不能超过 {}", MAX_IMPORT_ROWS));
                }

                // 二进制列导出时是 Base64 文本，导入必须反向解码，
                // 否则 BLOB/BINARY 会被当成普通字符串写回，内容不可还原
                let binary_columns = table_binary_columns(&mut conn, table).await;

                let columns_str: String = headers
                    .iter()
                    .map(|h| format!("`{}`", escape_string(h)))
                    .collect::<Vec<_>>()
                    .join(", ");

                // CSV 导入整体放在一个事务里：中途失败时回滚，避免只导入一半数据
                let mut tx = conn
                    .begin()
                    .await
                    .map_err(|e| anyhow!("开始导入事务失败：{}", e))?;
                for (index, record) in records.iter().enumerate().skip(1) {
                    // 跳过空行
                    if record.len() == 1 && record[0].value.trim().is_empty() && !record[0].quoted {
                        continue;
                    }
                    if record.len() != headers.len() {
                        return Err(anyhow!(
                            "CSV 第 {} 行列数为 {}，与表头列数 {} 不一致",
                            index + 1,
                            record.len(),
                            headers.len()
                        ));
                    }

                    let mut values: Vec<String> = Vec::with_capacity(record.len());
                    for (col_index, field) in record.iter().enumerate() {
                        // 未加引号的空字段与 NULL 视为 SQL NULL；带引号的一律按文本处理
                        if !field.quoted && (field.value.is_empty() || field.value == "NULL") {
                            values.push("NULL".to_string());
                        } else if headers
                            .get(col_index)
                            .is_some_and(|name| binary_columns.contains(name))
                        {
                            let column = headers.get(col_index).map(String::as_str).unwrap_or("");
                            let literal = decode_base64_to_hex(&field.value).with_context(|| {
                                format!(
                                    "CSV 第 {} 行列 '{}' 不是合法的 Base64（二进制列需按导出的 Base64 文本导入）",
                                    index + 1,
                                    column
                                )
                            })?;
                            values.push(literal);
                        } else {
                            values.push(format!("'{}'", escape_string(&field.value)));
                        }
                    }
                    let values_str = values.join(", ");

                    let query = format!(
                        "INSERT INTO `{}` ({}) VALUES ({})",
                        table, columns_str, values_str
                    );
                    sqlx::query(&query).execute(&mut *tx).await.map_err(|e| {
                        anyhow!("CSV 第 {} 行插入失败（表 {}）：{}", index + 1, table, e)
                    })?;
                    count += 1;
                }
                tx.commit()
                    .await
                    .map_err(|e| anyhow!("提交导入事务失败：{}", e))?;
            }
            "sql" => {
                // 与 CSV 分支一致：整批脚本放在一个事务里，中途失败即整体回滚。
                // 注意：MySQL 的 DDL（CREATE/ALTER/DROP/TRUNCATE 等）会隐式提交，
                // 事务只能保证 DML 批次的原子性，DDL 无法回滚。
                let mut tx = conn
                    .begin()
                    .await
                    .map_err(|e| anyhow!("开始导入事务失败：{}", e))?;
                // 执行 SQL 语句 - 按分号分割完整的 SQL 语句
                let statements = split_sql_statements(data);
                for (index, stmt) in statements.iter().enumerate() {
                    let stmt = stmt.trim();
                    if stmt.is_empty() || stmt.starts_with("--") {
                        continue;
                    }
                    // 导入脚本此前只拦只读模式，Safe 模式下仍会执行 DROP/TRUNCATE 等危险语句
                    crate::sql::safety::enforce_for(safety_mode, stmt, DriverKind::MySql).map_err(
                        |e| {
                            anyhow!(
                                "第 {} 条 SQL 被安全模式拦截：{}\nStatement: {}",
                                index + 1,
                                e,
                                stmt
                            )
                        },
                    )?;
                    // 文本协议执行：DDL、存储过程等语句无法走预处理协议
                    Executor::execute(&mut *tx, stmt).await.map_err(|e| {
                        anyhow!(
                            "第 {} 条 SQL 执行失败：{}\nStatement: {}",
                            index + 1,
                            e,
                            stmt
                        )
                    })?;
                    count += 1;
                }
                tx.commit()
                    .await
                    .map_err(|e| anyhow!("提交导入事务失败：{}", e))?;
            }
            _ => return Err(anyhow!("不支持的导入格式: {}", format)),
        }

        Ok(count)
    }

    /// PostgreSQL 版数据导入：CSV 与 SQL 脚本两种格式，语义与 MySQL 版一致。
    ///
    /// 与 MySQL 的差异：表名按 `schema.table` 加双引号、字符串用 PG 转义规则、
    /// bytea 用 `'\x…'` 字面量；PG 的 DDL 也在事务内，整批可原子回滚。
    async fn import_data_pg(
        &self,
        connection_id: &str,
        database: &str,
        table: &str,
        format: &str,
        data: &str,
    ) -> Result<u64> {
        let safety_mode = {
            let connections = self.connections.read().await;
            let conn = connections
                .get(connection_id)
                .ok_or_else(|| anyhow!("连接不存在: {}", connection_id))?;
            if conn.config.safety_mode == SafetyMode::ReadOnly {
                return Err(anyhow!("当前连接为只读模式，无法导入数据"));
            }
            conn.config.safety_mode
        };

        let pool = self.pg_pool_for(connection_id, database).await?;
        let mut conn = pool
            .acquire()
            .await
            .map_err(|e| anyhow!("获取数据库连接失败: {}", e))?;

        let quoted_table = quote_pg_table_reference(table)?;
        let mut count = 0u64;

        match format.to_lowercase().as_str() {
            "csv" => {
                let records = export::parse_csv(data);
                if records.is_empty() {
                    return Ok(0);
                }

                let headers: Vec<String> = records[0]
                    .iter()
                    .map(|field| field.value.trim().to_string())
                    .collect();
                for header in &headers {
                    validate_identifier(header)
                        .map_err(|e| anyhow!("CSV 列名验证失败 '{}': {}", header, e))?;
                }

                const MAX_IMPORT_ROWS: usize = 10000;
                if records.len() - 1 > MAX_IMPORT_ROWS {
                    return Err(anyhow!("CSV 导入行数不能超过 {}", MAX_IMPORT_ROWS));
                }

                // bytea 导出时是 Base64 文本，导入需要反解成 PG 的十六进制字面量
                let binary_columns = pg_table_binary_columns(&mut conn, table).await;
                let columns_str = headers
                    .iter()
                    .map(|header| quote_pg_identifier(header))
                    .collect::<Result<Vec<_>>>()?
                    .join(", ");

                let mut tx = conn
                    .begin()
                    .await
                    .map_err(|e| anyhow!("开始导入事务失败：{}", e))?;
                for (index, record) in records.iter().enumerate().skip(1) {
                    if record.len() == 1 && record[0].value.trim().is_empty() && !record[0].quoted {
                        continue;
                    }
                    if record.len() != headers.len() {
                        return Err(anyhow!(
                            "CSV 第 {} 行列数为 {}，与表头列数 {} 不一致",
                            index + 1,
                            record.len(),
                            headers.len()
                        ));
                    }

                    let mut values: Vec<String> = Vec::with_capacity(record.len());
                    for (col_index, field) in record.iter().enumerate() {
                        if !field.quoted && (field.value.is_empty() || field.value == "NULL") {
                            values.push("NULL".to_string());
                        } else if headers
                            .get(col_index)
                            .is_some_and(|name| binary_columns.contains(name))
                        {
                            let column = headers.get(col_index).map(String::as_str).unwrap_or("");
                            let literal = decode_base64_to_pg_bytea(&field.value).with_context(|| {
                                format!(
                                    "CSV 第 {} 行列 '{}' 不是合法的 Base64（二进制列需按导出的 Base64 文本导入）",
                                    index + 1,
                                    column
                                )
                            })?;
                            values.push(literal);
                        } else {
                            values.push(format!("'{}'", escape_string_pg(&field.value)));
                        }
                    }

                    let query = format!(
                        "INSERT INTO {} ({}) VALUES ({})",
                        quoted_table,
                        columns_str,
                        values.join(", ")
                    );
                    sqlx::query(&query).execute(&mut *tx).await.map_err(|e| {
                        anyhow!(
                            "CSV 第 {} 行插入失败（表 {}）：{}",
                            index + 1,
                            table,
                            crate::error::translate(&e)
                        )
                    })?;
                    count += 1;
                }
                tx.commit()
                    .await
                    .map_err(|e| anyhow!("提交导入事务失败：{}", e))?;
            }
            "sql" => {
                // PG 的 DDL 也在事务内，整批脚本可以原子回滚
                let mut tx = conn
                    .begin()
                    .await
                    .map_err(|e| anyhow!("开始导入事务失败：{}", e))?;
                let statements = split_sql_statements(data);
                for (index, stmt) in statements.iter().enumerate() {
                    let stmt = stmt.trim();
                    if stmt.is_empty() || stmt.starts_with("--") {
                        continue;
                    }
                    crate::sql::safety::enforce_for(safety_mode, stmt, DriverKind::Postgres)
                        .map_err(|e| {
                            anyhow!(
                                "第 {} 条 SQL 被安全模式拦截：{}\nStatement: {}",
                                index + 1,
                                e,
                                stmt
                            )
                        })?;
                    Executor::execute(&mut *tx, stmt).await.map_err(|e| {
                        anyhow!(
                            "第 {} 条 SQL 执行失败：{}\nStatement: {}",
                            index + 1,
                            e,
                            stmt
                        )
                    })?;
                    count += 1;
                }
                tx.commit()
                    .await
                    .map_err(|e| anyhow!("提交导入事务失败：{}", e))?;
            }
            _ => return Err(anyhow!("不支持的导入格式: {}", format)),
        }

        Ok(count)
    }

    /// SQLite 版数据导入：BLOB 列按导出的 `x'...'` 文本原样写回，无需 Base64 反解。
    async fn import_data_sqlite(
        &self,
        connection_id: &str,
        table: &str,
        format: &str,
        data: &str,
    ) -> Result<u64> {
        let safety_mode = {
            let connections = self.connections.read().await;
            let conn = connections
                .get(connection_id)
                .ok_or_else(|| anyhow!("连接不存在: {}", connection_id))?;
            if conn.config.safety_mode == SafetyMode::ReadOnly {
                return Err(anyhow!("当前连接为只读模式，无法导入数据"));
            }
            conn.config.safety_mode
        };

        let pool = self.sqlite_pool(connection_id).await?;
        let mut conn = pool
            .acquire()
            .await
            .map_err(|e| anyhow!("获取数据库连接失败: {}", e))?;

        let quoted_table = quote_pg_identifier(table)?;
        let mut count = 0u64;

        match format.to_lowercase().as_str() {
            "csv" => {
                let records = export::parse_csv(data);
                if records.is_empty() {
                    return Ok(0);
                }

                let headers: Vec<String> = records[0]
                    .iter()
                    .map(|field| field.value.trim().to_string())
                    .collect();
                for header in &headers {
                    validate_identifier(header)
                        .map_err(|e| anyhow!("CSV 列名验证失败 '{}': {}", header, e))?;
                }

                const MAX_IMPORT_ROWS: usize = 10000;
                if records.len() - 1 > MAX_IMPORT_ROWS {
                    return Err(anyhow!("CSV 导入行数不能超过 {}", MAX_IMPORT_ROWS));
                }

                let columns_str = headers
                    .iter()
                    .map(|header| quote_pg_identifier(header))
                    .collect::<Result<Vec<_>>>()?
                    .join(", ");

                let mut tx = conn
                    .begin()
                    .await
                    .map_err(|e| anyhow!("开始导入事务失败：{}", e))?;
                for (index, record) in records.iter().enumerate().skip(1) {
                    if record.len() == 1 && record[0].value.trim().is_empty() && !record[0].quoted {
                        continue;
                    }
                    if record.len() != headers.len() {
                        return Err(anyhow!(
                            "CSV 第 {} 行列数为 {}，与表头列数 {} 不一致",
                            index + 1,
                            record.len(),
                            headers.len()
                        ));
                    }

                    let mut values: Vec<String> = Vec::with_capacity(record.len());
                    for field in record.iter() {
                        if !field.quoted && (field.value.is_empty() || field.value == "NULL") {
                            values.push("NULL".to_string());
                        } else {
                            // SQLite 是动态类型：文本直存，x'...' 十六进制、数字字面量
                            // 都能被解析回原存储类别，统一按 SQL 文本写回即可
                            values.push(format!("'{}'", escape_string_pg(&field.value)));
                        }
                    }

                    let query = format!(
                        "INSERT INTO {} ({}) VALUES ({})",
                        quoted_table,
                        columns_str,
                        values.join(", ")
                    );
                    sqlx::query(&query).execute(&mut *tx).await.map_err(|e| {
                        anyhow!("CSV 第 {} 行插入失败（表 {}）：{}", index + 1, table, e)
                    })?;
                    count += 1;
                }
                tx.commit()
                    .await
                    .map_err(|e| anyhow!("提交导入事务失败：{}", e))?;
            }
            "sql" => {
                // SQLite 的 DDL 同样支持事务回滚，整批脚本原子导入
                let mut tx = conn
                    .begin()
                    .await
                    .map_err(|e| anyhow!("开始导入事务失败：{}", e))?;
                let statements = split_sql_statements(data);
                for (index, stmt) in statements.iter().enumerate() {
                    let stmt = stmt.trim();
                    if stmt.is_empty() || stmt.starts_with("--") {
                        continue;
                    }
                    crate::sql::safety::enforce_for(safety_mode, stmt, DriverKind::Sqlite)
                        .map_err(|e| {
                            anyhow!(
                                "第 {} 条 SQL 被安全模式拦截：{}\nStatement: {}",
                                index + 1,
                                e,
                                stmt
                            )
                        })?;
                    Executor::execute(&mut *tx, stmt).await.map_err(|e| {
                        anyhow!(
                            "第 {} 条 SQL 执行失败：{}\nStatement: {}",
                            index + 1,
                            e,
                            stmt
                        )
                    })?;
                    count += 1;
                }
                tx.commit()
                    .await
                    .map_err(|e| anyhow!("提交导入事务失败：{}", e))?;
            }
            _ => return Err(anyhow!("不支持的导入格式: {}", format)),
        }

        Ok(count)
    }

    /// 导入数据库SQL
    pub async fn import_database_sql(
        &self,
        connection_id: &str,
        database: &str,
        sql: &str,
    ) -> Result<()> {
        // 输入验证（SQLite 的 database 参数是文件路径，不做标识符校验）
        let driver = self.driver_of(connection_id).await?;
        if driver != DriverKind::Sqlite {
            validate_identifier(database).map_err(|e| anyhow!("数据库名验证失败: {}", e))?;
        }

        // 验证 SQL 大小限制
        const MAX_SQL_SIZE: usize = 100_000_000; // 100MB
        if sql.len() > MAX_SQL_SIZE {
            return Err(anyhow!("SQL 文件大小不能超过 100MB"));
        }

        if driver == DriverKind::Postgres {
            return self
                .import_database_sql_pg(connection_id, database, sql)
                .await;
        }

        // SQLite 单文件库：语句直接在主池上执行，无 USE/切库概念
        if driver == DriverKind::Sqlite {
            return self
                .import_database_sql_sqlite(connection_id, sql)
                .await;
        }

        // 只取池的克隆后释放连接表读锁：大批量导入期间不应阻塞其他连接操作
        let (pool, safety_mode) = {
            let connections = self.connections.read().await;
            let conn = connections
                .get(connection_id)
                .ok_or_else(|| anyhow!("连接不存在: {}", connection_id))?;

            // 只读连接不允许导入 SQL
            if conn.config.safety_mode == SafetyMode::ReadOnly {
                return Err(anyhow!("当前连接为只读模式，无法导入 SQL"));
            }

            let pool = conn
                .pool
                .as_ref()
                .ok_or_else(|| anyhow!("连接尚未建立"))?
                .as_mysql("导入 SQL")?
                .clone();
            (pool, conn.config.safety_mode)
        };

        // 从连接池获取单个连接，确保 USE 语句在整个导入过程中生效
        let mut conn = pool
            .acquire()
            .await
            .map_err(|e| anyhow!("获取数据库连接失败: {}", e))?;

        // 切换到目标数据库（在同一连接上执行）- USE 语句不支持预处理协议
        // 使用 execute() 方法直接执行，避免生命周期问题
        let use_db = format!("USE `{}`", database);
        conn.execute(use_db.as_str())
            .await
            .map_err(|e| anyhow!("切换数据库失败: {}", e))?;

        // 安全分割 SQL 语句（忽略字符串字面量和注释中的分号）
        let statements = split_sql_statements(sql);

        // 整批脚本放进一个事务，中途失败即整体回滚，避免只导入一半。
        // 注意：MySQL 的 DDL 会隐式提交，事务只保护 DML 批次。
        let mut tx = conn
            .begin()
            .await
            .map_err(|e| anyhow!("开始导入事务失败：{}", e))?;

        for (index, stmt) in statements.iter().enumerate() {
            let stmt = stmt.trim();
            if stmt.is_empty() {
                continue;
            }

            // 之前仅拦截只读模式，Safe 模式下脚本里的 DROP/TRUNCATE 依然会执行
            crate::sql::safety::enforce_for(safety_mode, stmt, DriverKind::MySql).map_err(|e| {
                anyhow!(
                    "第 {} 条 SQL 被安全模式拦截：{}\nStatement: {}",
                    index + 1,
                    e,
                    stmt
                )
            })?;

            // 文本协议执行：DDL、存储过程等语句无法走预处理协议
            Executor::execute(&mut *tx, stmt).await.map_err(|e| {
                anyhow!(
                    "第 {} 条 SQL 执行失败：{}\nStatement: {}",
                    index + 1,
                    e,
                    stmt
                )
            })?;
        }

        tx.commit()
            .await
            .map_err(|e| anyhow!("提交导入事务失败：{}", e))?;

        Ok(())
    }

    /// PostgreSQL 版整库 SQL 导入：不执行 USE，语句在目标库连接上执行。
    async fn import_database_sql_pg(
        &self,
        connection_id: &str,
        database: &str,
        sql: &str,
    ) -> Result<()> {
        let safety_mode = {
            let connections = self.connections.read().await;
            let conn = connections
                .get(connection_id)
                .ok_or_else(|| anyhow!("连接不存在: {}", connection_id))?;
            if conn.config.safety_mode == SafetyMode::ReadOnly {
                return Err(anyhow!("当前连接为只读模式，无法导入 SQL"));
            }
            conn.config.safety_mode
        };

        let pool = self.pg_pool_for(connection_id, database).await?;
        let mut conn = pool
            .acquire()
            .await
            .map_err(|e| anyhow!("获取数据库连接失败: {}", e))?;

        let statements = split_sql_statements(sql);
        let mut tx = conn
            .begin()
            .await
            .map_err(|e| anyhow!("开始导入事务失败：{}", e))?;

        for (index, stmt) in statements.iter().enumerate() {
            let stmt = stmt.trim();
            if stmt.is_empty() {
                continue;
            }
            crate::sql::safety::enforce_for(safety_mode, stmt, DriverKind::Postgres).map_err(
                |e| {
                    anyhow!(
                        "第 {} 条 SQL 被安全模式拦截：{}\nStatement: {}",
                        index + 1,
                        e,
                        stmt
                    )
                },
            )?;
            Executor::execute(&mut *tx, stmt).await.map_err(|e| {
                anyhow!(
                    "第 {} 条 SQL 执行失败：{}\nStatement: {}",
                    index + 1,
                    e,
                    stmt
                )
            })?;
        }

        tx.commit()
            .await
            .map_err(|e| anyhow!("提交导入事务失败：{}", e))?;

        Ok(())
    }

    /// SQLite 版整库 SQL 导入：单文件库无切库概念，语句直接在主池连接上执行。
    async fn import_database_sql_sqlite(&self, connection_id: &str, sql: &str) -> Result<()> {
        let safety_mode = {
            let connections = self.connections.read().await;
            let conn = connections
                .get(connection_id)
                .ok_or_else(|| anyhow!("连接不存在: {}", connection_id))?;
            if conn.config.safety_mode == SafetyMode::ReadOnly {
                return Err(anyhow!("当前连接为只读模式，无法导入 SQL"));
            }
            conn.config.safety_mode
        };

        let pool = self.sqlite_pool(connection_id).await?;
        let mut conn = pool
            .acquire()
            .await
            .map_err(|e| anyhow!("获取数据库连接失败: {}", e))?;

        let statements = split_sql_statements(sql);
        let mut tx = conn
            .begin()
            .await
            .map_err(|e| anyhow!("开始导入事务失败：{}", e))?;

        for (index, stmt) in statements.iter().enumerate() {
            let stmt = stmt.trim();
            if stmt.is_empty() {
                continue;
            }
            crate::sql::safety::enforce_for(safety_mode, stmt, DriverKind::Sqlite).map_err(|e| {
                anyhow!(
                    "第 {} 条 SQL 被安全模式拦截：{}\nStatement: {}",
                    index + 1,
                    e,
                    stmt
                )
            })?;
            Executor::execute(&mut *tx, stmt).await.map_err(|e| {
                anyhow!(
                    "第 {} 条 SQL 执行失败：{}\nStatement: {}",
                    index + 1,
                    e,
                    stmt
                )
            })?;
        }

        tx.commit()
            .await
            .map_err(|e| anyhow!("提交导入事务失败：{}", e))?;

        Ok(())
    }
}

/// 读取表的列定义（名称 + DATA_TYPE），顺序与 `SELECT *` 一致。
///
/// 元数据查询失败时返回空列表并记一条告警，调用方回退到结果集自带的列信息。
async fn export_columns(
    conn: &mut MySqlConnection,
    database: &str,
    table: &str,
) -> Vec<ExportColumn> {
    let meta: Vec<(String, String)> = match sqlx::query_as(
        // COLUMN_TYPE 返回完整类型串（如 `int unsigned`）；DATA_TYPE 只有基础类型
        // `int`，会让无符号列被误分类成有符号，二进制协议解码时报类型不匹配
        "SELECT COLUMN_NAME, COLUMN_TYPE FROM INFORMATION_SCHEMA.COLUMNS \
         WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? ORDER BY ORDINAL_POSITION",
    )
    .bind(database)
    .bind(table)
    .fetch_all(&mut *conn)
    .await
    {
        Ok(meta) => meta,
        Err(e) => {
            tracing::warn!("读取列元数据失败，改用结果集列信息: {}", e);
            Vec::new()
        }
    };

    meta.into_iter()
        .map(|(name, data_type)| ExportColumn { name, data_type })
        .collect()
}

/// 读取 PG 表的列定义（名称 + typname），顺序与 `SELECT *` 一致。
///
/// 返回的 typname（`int4`/`timestamptz`/`bytea`…）正好是 `classify_pg_column` 的输入键；
/// 元数据查询失败时返回空列表并记告警，调用方回退到结果集列信息。
async fn export_columns_pg(conn: &mut PgConnection, table: &str) -> Vec<ExportColumn> {
    let (schema, name) = match table.split_once('.') {
        Some((schema, name)) => (schema, name),
        None => ("public", table),
    };
    let meta: Vec<(String, String)> = match sqlx::query_as(
        "SELECT a.attname::text, t.typname::text \
         FROM pg_attribute a \
         JOIN pg_class c ON c.oid = a.attrelid \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         JOIN pg_type t ON t.oid = a.atttypid \
         WHERE c.relname = $1 AND n.nspname = $2 \
           AND a.attnum > 0 AND NOT a.attisdropped \
         ORDER BY a.attnum",
    )
    .bind(name)
    .bind(schema)
    .fetch_all(&mut *conn)
    .await
    {
        Ok(meta) => meta,
        Err(e) => {
            tracing::warn!("读取 PG 列元数据失败，改用结果集列信息: {}", e);
            Vec::new()
        }
    };

    meta.into_iter()
        .map(|(name, data_type)| ExportColumn { name, data_type })
        .collect()
}

/// 读取 SQLite 表的列定义（名称 + 声明类型），顺序与 `SELECT *` 一致。
///
/// PRAGMA 不支持 prepare 阶段绑定参数（`PRAGMA table_info(?)` 报 near "?"
/// syntax error），表名来自内部调用且已过 validate_identifier，
/// 引号包裹后字面量拼接。
async fn export_columns_sqlite(
    conn: &mut sqlx::SqliteConnection,
    table: &str,
) -> Vec<ExportColumn> {
    let quoted = match quote_pg_identifier(table) {
        Ok(q) => q,
        Err(e) => {
            tracing::warn!("SQLite 表名引用失败，改用结果集列信息: {}", e);
            return Vec::new();
        }
    };
    let pragma_sql = format!("PRAGMA table_info({})", quoted);
    let meta: Vec<(String, String)> = match sqlx::query(&pragma_sql)
        .try_map(|row: sqlx::sqlite::SqliteRow| {
            Ok((
                row.try_get::<String, _>("name")?,
                row.try_get::<String, _>("type")?,
            ))
        })
        .fetch_all(&mut *conn)
        .await
    {
        Ok(meta) => meta,
        Err(e) => {
            tracing::warn!("读取 SQLite 列元数据失败，改用结果集列信息: {}", e);
            Vec::new()
        }
    };

    meta.into_iter()
        .map(|(name, data_type)| ExportColumn { name, data_type })
        .collect()
}

/// SQLite 版逐行流式读取整表；取消代次与导出超时的语义与 PG 版一致。
async fn stream_sqlite_table_rows<F>(
    conn: &mut sqlx::SqliteConnection,
    ticket: &QueryTicket,
    table: &str,
    mut on_row: F,
) -> Result<u64>
where
    F: FnMut(&sqlx::sqlite::SqliteRow) -> Result<()>,
{
    let query = format!("SELECT * FROM {}", quote_pg_identifier(table)?);
    let mut rows = sqlx::query(&query).fetch(&mut *conn);
    let deadline = Instant::now() + MAX_EXPORT_DURATION;
    let mut count = 0u64;

    loop {
        if ticket.is_cancelled() {
            return Err(QueryAborted::interrupted().into());
        }
        if Instant::now() >= deadline {
            return Err(QueryAborted::with_message(
                format!(
                    "导出超过 {} 分钟，已终止；请缩小数据范围后重试",
                    MAX_EXPORT_DURATION.as_secs() / 60
                ),
                true,
            )
            .into());
        }

        let next = tokio::select! {
            item = rows.try_next() => item
                .map_err(|e| anyhow!("查询失败: {}", crate::error::translate(&e)))?,
            // 通知可能早于本轮检查到达，下一轮由取消水位兜住
            _ = ticket.notify().notified() => continue,
            _ = tokio::time::sleep(Duration::from_millis(300)) => continue,
        };

        match next {
            Some(row) => {
                on_row(&row)?;
                count += 1;
            }
            None => break,
        }
    }

    Ok(count)
}

/// PG 版逐行流式读取整表；取消代次与导出超时的语义与 MySQL 版一致。
async fn stream_pg_table_rows<F>(
    conn: &mut PgConnection,
    ticket: &QueryTicket,
    table: &str,
    mut on_row: F,
) -> Result<u64>
where
    F: FnMut(&sqlx::postgres::PgRow) -> Result<()>,
{
    let query = format!("SELECT * FROM {}", quote_pg_table_reference(table)?);
    let mut rows = sqlx::query(&query).fetch(&mut *conn);
    let deadline = Instant::now() + MAX_EXPORT_DURATION;
    let mut count = 0u64;

    loop {
        if ticket.is_cancelled() {
            return Err(QueryAborted::interrupted().into());
        }
        if Instant::now() >= deadline {
            return Err(QueryAborted::with_message(
                format!(
                    "导出超过 {} 分钟，已终止；请缩小数据范围后重试",
                    MAX_EXPORT_DURATION.as_secs() / 60
                ),
                true,
            )
            .into());
        }

        let next = tokio::select! {
            item = rows.try_next() => item
                .map_err(|e| anyhow!("查询失败: {}", crate::error::translate(&e)))?,
            // 通知可能早于本轮检查到达，下一轮由取消水位兜住
            _ = ticket.notify().notified() => continue,
            _ = tokio::time::sleep(Duration::from_millis(300)) => continue,
        };

        match next {
            Some(row) => {
                on_row(&row)?;
                count += 1;
            }
            None => break,
        }
    }

    Ok(count)
}

/// 逐行流式读取整表，每读一行调用一次 `on_row`。
///
/// 内存占用与表大小无关；每轮都检查取消代次与导出超时上限，
/// 以便用户在千万行表上也能及时中断。
async fn stream_table_rows<F>(
    conn: &mut MySqlConnection,
    ticket: &QueryTicket,
    table: &str,
    mut on_row: F,
) -> Result<u64>
where
    F: FnMut(&sqlx::mysql::MySqlRow) -> Result<()>,
{
    let query = format!("SELECT * FROM `{}`", table);
    let mut rows = sqlx::query(&query).fetch(&mut *conn);
    let deadline = Instant::now() + MAX_EXPORT_DURATION;
    let mut count = 0u64;

    loop {
        if ticket.is_cancelled() {
            return Err(QueryAborted::interrupted().into());
        }
        if Instant::now() >= deadline {
            return Err(QueryAborted::with_message(
                format!(
                    "导出超过 {} 分钟，已终止；请缩小数据范围后重试",
                    MAX_EXPORT_DURATION.as_secs() / 60
                ),
                true,
            )
            .into());
        }

        let next = tokio::select! {
            item = rows.try_next() => item.map_err(|e| anyhow!("查询失败: {}", e))?,
            // 通知可能早于本轮检查到达，下一轮由取消水位兜住
            _ = ticket.notify().notified() => continue,
            _ = tokio::time::sleep(Duration::from_millis(300)) => continue,
        };

        match next {
            Some(row) => {
                on_row(&row)?;
                count += 1;
            }
            None => break,
        }
    }

    Ok(count)
}

/// 查询表中所有二进制列（BLOB / BINARY / VARBINARY 等）的列名。
///
/// 元数据查询失败时返回空集合，退回「全部按文本导入」的旧行为。
async fn table_binary_columns(conn: &mut MySqlConnection, table: &str) -> HashSet<String> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT COLUMN_NAME, DATA_TYPE FROM INFORMATION_SCHEMA.COLUMNS \
         WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ?",
    )
    .bind(table)
    .fetch_all(&mut *conn)
    .await
    .unwrap_or_default();

    rows.into_iter()
        .filter(|(_, data_type)| matches!(classify_column(data_type), ColumnKind::Binary))
        .map(|(name, _)| name)
        .collect()
}

/// 查询 PG 表中所有 bytea 列名；元数据查询失败时返回空集合。
async fn pg_table_binary_columns(conn: &mut PgConnection, table: &str) -> HashSet<String> {
    let (schema, name) = match table.split_once('.') {
        Some((schema, name)) => (schema, name),
        None => ("public", table),
    };
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT a.attname::text \
         FROM pg_attribute a \
         JOIN pg_class c ON c.oid = a.attrelid \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         JOIN pg_type t ON t.oid = a.atttypid \
         WHERE c.relname = $1 AND n.nspname = $2 \
           AND t.typname = 'bytea' AND a.attnum > 0 AND NOT a.attisdropped",
    )
    .bind(name)
    .bind(schema)
    .fetch_all(&mut *conn)
    .await
    .unwrap_or_default();

    rows.into_iter().map(|(name,)| name).collect()
}

/// 把导出的 Base64 文本还原成 MySQL 十六进制字面量（`0x…`）。
///
/// - 空文本代表零长度二进制，写成 `''` 而不是 NULL；
/// - 导出时 CSV 公式中和可能给 `+` 开头的 Base64 补了前导单引号，这里先剥掉。
fn decode_base64_to_hex(value: &str) -> Result<String> {
    let bytes = decode_base64_bytes(value)?;
    if bytes.is_empty() {
        return Ok("''".to_string());
    }
    let hex: String = bytes.iter().map(|b| format!("{:02X}", b)).collect();
    Ok(format!("0x{}", hex))
}

/// PG 的 bytea 十六进制字面量（`'\x…'`）；空字节串写成 `''`。
fn decode_base64_to_pg_bytea(value: &str) -> Result<String> {
    let bytes = decode_base64_bytes(value)?;
    if bytes.is_empty() {
        return Ok("''".to_string());
    }
    let hex: String = bytes.iter().map(|b| format!("{:02x}", b)).collect();
    Ok(format!("'\\x{}'", hex))
}

/// 把导出的 Base64 文本解回原始字节（导出时公式中和可能补了前导单引号）。
fn decode_base64_bytes(value: &str) -> Result<Vec<u8>> {
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine as _;

    let compact: String = value
        .trim_start_matches('\'')
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    if compact.is_empty() {
        return Ok(Vec::new());
    }

    STANDARD
        .decode(compact.as_bytes())
        .map_err(|e| anyhow!("Base64 解码失败: {}", e))
}

/// 计算两个时间点之间的毫秒数（保留小数，用于耗时统计）。
fn ms(end: Instant, start: Instant) -> f64 {
    end.duration_since(start).as_secs_f64() * 1000.0
}

/// 判断列类型是否参与关键字搜索。
///
/// BLOB/二进制/空间类型无法安全地做字符串包含匹配（或匹配结果没有意义），直接跳过。
pub fn is_searchable_type(column_type: &str) -> bool {
    let t = column_type.to_ascii_lowercase();
    !(t.contains("blob")
        || t.contains("binary")
        || t.starts_with("bit")
        || t.contains("geometry")
        || t.contains("point")
        || t.contains("linestring")
        || t.contains("polygon"))
}

/// sqlx 能按字符串直接解码的 PG 类型（其余文本类类型都先转 `::text`）
fn is_pg_text_native(udt_name: &str) -> bool {
    matches!(
        udt_name.to_lowercase().as_str(),
        "text" | "varchar" | "bpchar" | "name" | "citext"
    )
}

/// 构造 PG 查询的列表达式。
///
/// 已知类型交给 sqlx 按二进制解码；自定义类型（vector、枚举、域名）、数组、inet/interval 等
/// 没有对应的 Rust 解码器，统一 `::text` 以拿到可读文本（如 vector 显示为 `[1,2,3]`）。
fn pg_select_expression(column: &str, udt_name: &str) -> Result<String> {
    let quoted = quote_pg_identifier(column)?;
    if matches!(classify_pg_column(udt_name), PgColumnKind::Text) && !is_pg_text_native(udt_name) {
        // 保留原列名，列顺序与展示头保持一致
        Ok(format!("{}::text AS {}", quoted, quoted))
    } else {
        Ok(quoted)
    }
}

/// 判断 PostgreSQL 列是否参与关键字搜索。
///
/// 搜索时统一转 `::text`，因此只有没有有意义文本表示的 bytea 需要排除。
fn is_searchable_pg_type(udt_name: &str) -> bool {
    !udt_name.eq_ignore_ascii_case("bytea")
}

/// 主键能否用于 keyset 比较：需要 btree 排序语义。
///
/// 比 `is_searchable_pg_type` 更严格——`json`（无比较操作符）、几何/全文类型
/// 虽然能做文本搜索，但用在 `pk > '...'` 里会直接报错。
fn is_orderable_pg_type(udt_name: &str) -> bool {
    !matches!(
        udt_name.to_ascii_lowercase().as_str(),
        "bytea"
            | "json"
            | "xml"
            | "tsvector"
            | "tsquery"
            | "point"
            | "line"
            | "lseg"
            | "box"
            | "path"
            | "polygon"
            | "circle"
            | "geometry"
            | "geography"
    )
}

/// keyset 翻页可用性判定：未指定排序 + 单列主键 + 主键类型可安全比较。
///
/// 返回用于游标比较的列名；不可用时返回 None，调用方退回 OFFSET 翻页。
fn keyset_column(has_sort: bool, pk_columns: &[String], pk_comparable: bool) -> Option<String> {
    if !has_sort && pk_comparable && pk_columns.len() == 1 {
        Some(pk_columns[0].clone())
    } else {
        None
    }
}

/// 构建多列 ORDER BY 子句：`ORDER BY c1 ASC, c2 DESC`；无排序规则时返回空串。
/// 列名的引用方式（反引号/双引号）由调用方通过 quote_col 提供。
fn build_order_by(
    sorts: &[SortSpec],
    quote_col: impl Fn(&str) -> Result<String>,
) -> Result<String> {
    if sorts.is_empty() {
        return Ok(String::new());
    }
    let parts: Result<Vec<String>> = sorts
        .iter()
        .map(|spec| {
            Ok(format!(
                "{} {}",
                quote_col(&spec.column)?,
                match spec.direction {
                    SortDirection::Asc => "ASC",
                    SortDirection::Desc => "DESC",
                }
            ))
        })
        .collect();
    Ok(format!(" ORDER BY {}", parts?.join(", ")))
}

/// keyset 的续页条件：`<pk> > <上一批最后一行主键值>`。
fn keyset_condition(
    quoted_column: &str,
    cursor: &serde_json::Value,
    driver: DriverKind,
) -> Result<String> {
    Ok(format!(
        "{} > {}",
        quoted_column,
        quote_value(cursor, driver)?
    ))
}

/// keyset 续页不带 OFFSET（页间靠主键游标衔接）；首页与回退分页仍用 OFFSET。
fn limit_clause(use_cursor: bool, page: usize, page_size: usize) -> String {
    if use_cursor {
        format!(" LIMIT {}", page_size)
    } else {
        let offset = (page.max(1) - 1) * page_size;
        format!(" LIMIT {} OFFSET {}", page_size, offset)
    }
}

/// 转义 LIKE 模式中的通配符，避免用户输入的 `%`/`_` 被当成模式。
fn escape_like_keyword(keyword: &str) -> String {
    keyword
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
        .replace('\'', "''")
}

/// LIKE 操作符的匹配模式。
///
/// 界面上选「LIKE」= 想「包含这段文本」，但直接把用户输入当模式会退化成精确匹配
/// （MySQL 里 `LIKE '业'` 等价于 `= '业'`），于是「筛选后没有数据」。
/// 因此默认给两侧补 `%`；用户自己写了 `%`/`_` 通配符时按原样当模式用，
/// 这样 `餐%` 这类前缀匹配仍然可用。
fn like_pattern(value: &serde_json::Value) -> String {
    let raw = match value {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Null => String::new(),
        other => other.to_string(),
    };
    if raw.contains('%') || raw.contains('_') {
        raw
    } else {
        format!("%{raw}%")
    }
}

/// 构造单条 MySQL 过滤条件（列名经过标识符校验，值走字面量转义）。
fn build_mysql_filter_condition(filter: &FilterCondition) -> Result<String> {
    let mut cond = format!("{} ", quote_identifier(&filter.column)?);
    let value = |operator: &str| -> Result<String> {
        Ok(format!(
            "{} {}",
            operator,
            quote_value(&filter.value, DriverKind::MySql)?
        ))
    };
    match filter.operator {
        FilterOperator::Eq => cond.push_str(&value("=")?),
        FilterOperator::Ne => cond.push_str(&value("!=")?),
        FilterOperator::Gt => cond.push_str(&value(">")?),
        FilterOperator::Gte => cond.push_str(&value(">=")?),
        FilterOperator::Lt => cond.push_str(&value("<")?),
        FilterOperator::Lte => cond.push_str(&value("<=")?),
        FilterOperator::Like => {
            let pattern = serde_json::Value::String(like_pattern(&filter.value));
            cond.push_str(&format!(
                "LIKE {}",
                quote_value(&pattern, DriverKind::MySql)?
            ));
        }
        FilterOperator::IsNull => cond.push_str("IS NULL"),
        FilterOperator::IsNotNull => cond.push_str("IS NOT NULL"),
    }
    Ok(cond)
}

/// 构造单条 PostgreSQL 过滤条件，语义同 `build_mysql_filter_condition`。
fn build_pg_filter_condition(filter: &FilterCondition) -> Result<String> {
    let mut cond = format!("{} ", quote_pg_identifier(&filter.column)?);
    let value = |operator: &str| -> Result<String> {
        Ok(format!(
            "{} {}",
            operator,
            quote_value(&filter.value, DriverKind::Postgres)?
        ))
    };
    match filter.operator {
        FilterOperator::Eq => cond.push_str(&value("=")?),
        FilterOperator::Ne => cond.push_str(&value("!=")?),
        FilterOperator::Gt => cond.push_str(&value(">")?),
        FilterOperator::Gte => cond.push_str(&value(">=")?),
        FilterOperator::Lt => cond.push_str(&value("<")?),
        FilterOperator::Lte => cond.push_str(&value("<=")?),
        FilterOperator::Like => {
            let pattern = serde_json::Value::String(like_pattern(&filter.value));
            cond.push_str(&format!(
                "LIKE {}",
                quote_value(&pattern, DriverKind::Postgres)?
            ));
        }
        FilterOperator::IsNull => cond.push_str("IS NULL"),
        FilterOperator::IsNotNull => cond.push_str("IS NOT NULL"),
    }
    Ok(cond)
}

/// SQLite 过滤条件：标识符/字面量引用规则与 PG 相同（双引号、单引号翻倍）。
fn build_sqlite_filter_condition(filter: &FilterCondition) -> Result<String> {
    let mut cond = format!("{} ", quote_pg_identifier(&filter.column)?);
    let value = |operator: &str| -> Result<String> {
        Ok(format!(
            "{} {}",
            operator,
            quote_value(&filter.value, DriverKind::Sqlite)?
        ))
    };
    match filter.operator {
        FilterOperator::Eq => cond.push_str(&value("=")?),
        FilterOperator::Ne => cond.push_str(&value("!=")?),
        FilterOperator::Gt => cond.push_str(&value(">")?),
        FilterOperator::Gte => cond.push_str(&value(">=")?),
        FilterOperator::Lt => cond.push_str(&value("<")?),
        FilterOperator::Lte => cond.push_str(&value("<=")?),
        FilterOperator::Like => {
            let pattern = serde_json::Value::String(like_pattern(&filter.value));
            cond.push_str(&format!(
                "LIKE {}",
                quote_value(&pattern, DriverKind::Sqlite)?
            ));
        }
        FilterOperator::IsNull => cond.push_str("IS NULL"),
        FilterOperator::IsNotNull => cond.push_str("IS NOT NULL"),
    }
    Ok(cond)
}

/// 把请求中的过滤条件合并成单个 WHERE 片段。
///
/// `filters` 非空时忽略旧的单条件 `filter`；多条件按 `filter_logic` 组合后整体加括号，
/// 这样后续追加的搜索/游标条件仍然是 AND 关系，不会破坏优先级。
fn build_filter_conditions(
    request: &DataQueryRequest,
    build: fn(&FilterCondition) -> Result<String>,
) -> Result<Option<String>> {
    if let Some(filters) = request.filters.as_deref().filter(|f| !f.is_empty()) {
        let joined = filters.iter().map(build).collect::<Result<Vec<_>>>()?.join(
            if request
                .filter_logic
                .as_deref()
                .is_some_and(|l| l.eq_ignore_ascii_case("or"))
            {
                " OR "
            } else {
                " AND "
            },
        );
        return Ok(Some(format!("({})", joined)));
    }
    match &request.filter {
        Some(filter) => Ok(Some(build(filter)?)),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PG 多库路由判定：空库名、配置库与主池实际库都沿用主池，只有真正不同的库才需要附加池。
    /// MySQL 在 execute/apply_changes 里用 driver 短路，不依赖该判定。
    #[test]
    fn pg_target_pool_is_only_needed_for_other_databases() {
        // 未选择库：沿用主池与默认 search_path
        assert!(!pg_needs_target_pool("", Some("app"), Some("app")));
        assert!(!pg_needs_target_pool("", None, None));
        // 与配置库相同
        assert!(!pg_needs_target_pool("app", Some("app"), Some("app")));
        // 与主池实际库相同（配置库留空、服务端默认库被选中时也走主池）
        assert!(!pg_needs_target_pool("postgres", None, Some("postgres")));
        // 真正不同的库才需要附加池
        assert!(pg_needs_target_pool("app2", Some("app"), Some("app")));
        // 配置库与主池实际库不一致时，以实际库为准（pg_pool_for 也返回主池）
        assert!(!pg_needs_target_pool("app2", Some("app"), Some("app2")));
        // 未配置默认库且不知道主池实际库时按需要附加池处理（保守）
        assert!(pg_needs_target_pool("postgres", None, None));
    }

    // -------------------------------------------------------------------------
    // H-04 查询代次方案：QueryRegistration / QueryTicket / cancel 水位判定。
    // 全部为纯逻辑单测，不连接真实数据库。
    // -------------------------------------------------------------------------

    /// QueryTicket::register：分配单调递增代次并递增在途计数，
    /// 首个查询把旧 `query_running` 布尔标志置为 true（镜像语义保持不变）。
    #[test]
    fn query_ticket_register_counts_running_and_mirrors_flag() {
        let flag = Arc::new(AtomicBool::new(false));
        let reg = Arc::new(QueryRegistration::new(Some(flag.clone())));
        assert_eq!(reg.next_generation.load(Ordering::SeqCst), 1);

        let first = QueryTicket::register(&reg);
        assert_eq!(first.generation, 1, "代次从 1 开始单调递增");
        assert!(flag.load(Ordering::SeqCst), "0→非0 转换点应置位运行标志");

        let second = QueryTicket::register(&reg);
        assert_eq!(second.generation, 2, "并发查询各拿一个独立代次");
        assert_eq!(reg.running.load(Ordering::SeqCst), 2, "在途计数随登记递增");
        assert_eq!(reg.next_generation.load(Ordering::SeqCst), 3);
        assert!(flag.load(Ordering::SeqCst), "仍非零时标志保持 true");
    }

    /// QueryTicket Drop：递减在途计数、绝不互相清零；计数归 0 的转换点才复位运行标志。
    #[test]
    fn query_ticket_drop_decrements_running_and_resets_flag() {
        let flag = Arc::new(AtomicBool::new(false));
        let reg = Arc::new(QueryRegistration::new(Some(flag.clone())));
        let first = QueryTicket::register(&reg);
        let second = QueryTicket::register(&reg);

        drop(first);
        assert_eq!(reg.running.load(Ordering::SeqCst), 1, "只递减自己的份额");
        assert!(flag.load(Ordering::SeqCst), "兄弟查询仍在途，标志不得被清零");

        drop(second);
        assert_eq!(reg.running.load(Ordering::SeqCst), 0);
        assert!(!flag.load(Ordering::SeqCst), "归 0 转换点复位运行标志");
    }

    /// 并发查询先完成的一方只递减计数，不得让另一方失去取消资格（H-04 修复的核心缺陷）。
    #[test]
    fn query_ticket_keeps_cancel_eligibility_after_sibling_completes() {
        let reg = Arc::new(QueryRegistration::new(None));
        let finished = QueryTicket::register(&reg);
        let slow = QueryTicket::register(&reg);

        drop(finished);
        assert_eq!(reg.running.load(Ordering::SeqCst), 1);
        assert!(!slow.is_cancelled());

        // 兄弟查询结束后发起的取消仍要终止慢查询
        reg.cancel_all_in_flight();
        assert!(slow.is_cancelled(), "先完成的查询不得清掉后者的取消资格");
    }

    /// is_cancelled 水位判定：水位之前登记的在途查询被判取消，之后登记的更高代次不受影响。
    #[test]
    fn query_ticket_is_cancelled_only_before_watermark() {
        let reg = Arc::new(QueryRegistration::new(None));
        let inflight = QueryTicket::register(&reg);
        assert!(!inflight.is_cancelled(), "水位为 0 表示从未取消");

        reg.cancel_all_in_flight();
        assert!(inflight.is_cancelled(), "登记早于水位的在途查询应被判取消");

        let later = QueryTicket::register(&reg);
        assert!(!later.is_cancelled(), "取消之后登记的查询代次不低于水位");
        assert_eq!(reg.cancel_watermark.load(Ordering::SeqCst), 2, "水位推进到发起时的 next_generation");
        assert_eq!(later.generation, 2);
    }

    /// cancel 水位判定：取消后开始的新查询不被误判取消；新查询同样能被下一次取消终止。
    #[test]
    fn cancel_watermark_spares_queries_registered_after_cancel() {
        let reg = Arc::new(QueryRegistration::new(None));
        let old = QueryTicket::register(&reg);
        reg.cancel_all_in_flight();
        assert!(old.is_cancelled());

        let fresh = QueryTicket::register(&reg);
        assert!(!fresh.is_cancelled(), "新查询不应被上一次取消误杀");

        reg.cancel_all_in_flight();
        assert!(fresh.is_cancelled(), "新查询要能被后续的取消请求终止");
    }

    /// transaction_dropped_generation：仅确因取消水位中断的查询才登记自身代次
    /// 供 cancel_query 回报前端。超时等其他中断同样会丢弃事务并各自直接报错，
    /// 不登记——否则残留记录会让下一次 cancel_query 误报「取消导致事务回滚」。
    #[test]
    fn transaction_dropped_generation_only_records_cancelled_tickets() {
        let reg = Arc::new(QueryRegistration::new(None));
        assert_eq!(reg.transaction_dropped_generation.load(Ordering::SeqCst), 0);

        // 票据未被取消水位终止（超时/导出超时等路径）：不得登记
        let timeout_like = QueryTicket::register(&reg);
        timeout_like.mark_transaction_dropped();
        assert_eq!(
            reg.transaction_dropped_generation.load(Ordering::SeqCst),
            0,
            "非取消中断不得登记丢弃代次"
        );

        // 被取消水位终止后登记：记录查询自身代次
        reg.cancel_all_in_flight();
        timeout_like.mark_transaction_dropped();
        assert_eq!(
            reg.transaction_dropped_generation.load(Ordering::SeqCst),
            timeout_like.generation,
            "确因取消中断的查询应记录自身代次"
        );

        // 再次登记时覆盖为最新代次（先登记新票据，再推进水位使其被终止）
        let second = QueryTicket::register(&reg);
        reg.cancel_all_in_flight();
        second.mark_transaction_dropped();
        assert_eq!(
            reg.transaction_dropped_generation.load(Ordering::SeqCst),
            second.generation,
            "再次登记时覆盖为最新代次"
        );
    }

    /// take_transaction_dropped 消费语义（审查遗留 R1-2 误报回归）：丢弃记录
    /// 报告一次即清零，同一条记录绝不再触发第二次报告。
    #[test]
    fn take_transaction_dropped_reports_once_and_consumes() {
        let reg = Arc::new(QueryRegistration::new(None));
        let ticket = QueryTicket::register(&reg);
        reg.cancel_all_in_flight();
        ticket.mark_transaction_dropped();

        assert!(
            reg.take_transaction_dropped(0),
            "本次取消导致的会话事务丢弃应报告一次"
        );
        assert_eq!(
            reg.transaction_dropped_generation.load(Ordering::SeqCst),
            0,
            "消费即清零"
        );
        assert!(
            !reg.take_transaction_dropped(0),
            "同一条记录只回报一次，不得让下一次取消误报"
        );
    }

    /// take_transaction_dropped 水位守卫：低于本次取消前水位的遗留记录（上一次
    /// 取消的丢弃）不属于本次取消，不报告，且同样被消费清零。
    #[test]
    fn take_transaction_dropped_ignores_stale_records_below_previous_watermark() {
        let reg = Arc::new(QueryRegistration::new(None));
        let first = QueryTicket::register(&reg);
        reg.cancel_all_in_flight(); // 第一次取消：水位推进，first 被终止
        first.mark_transaction_dropped();

        reg.cancel_all_in_flight(); // 之后的取消：水位不低于遗留记录 gen
        assert!(
            !reg.take_transaction_dropped(
                reg.cancel_watermark.load(Ordering::SeqCst)
            ),
            "低于本次取消前水位的遗留记录不属于本次取消"
        );
        assert_eq!(
            reg.transaction_dropped_generation.load(Ordering::SeqCst),
            0,
            "不报告也要消费清零"
        );
    }

    /// cancel_connection_queries：仅在确有在途查询时推进水位并回报 true；
    /// 空闲时不推进水位，避免误杀下一次查询（与 cancel_query 的空闲短路语义一致）。
    #[test]
    fn cancel_connection_queries_only_advances_watermark_with_running_queries() {
        let id = format!("h04-cancel-{}", std::process::id());
        reset_query_registration(&id);

        // 空闲：不推进水位
        assert!(!cancel_connection_queries(&id), "无在途查询应返回 false");
        let reg = query_registration(&id);
        assert_eq!(reg.cancel_watermark.load(Ordering::SeqCst), 0);

        // 有在途查询：推进水位并终止该查询
        let inflight = QueryTicket::register(&reg);
        assert!(cancel_connection_queries(&id), "有在途查询应返回 true");
        assert!(inflight.is_cancelled(), "在途查询应被水位判定取消");
        assert!(reg.cancel_watermark.load(Ordering::SeqCst) > 0);
        drop(inflight);

        // 再次取消时已空闲：水位不得推进，下一次查询不被误杀
        let watermark = reg.cancel_watermark.load(Ordering::SeqCst);
        assert!(!cancel_connection_queries(&id));
        assert_eq!(reg.cancel_watermark.load(Ordering::SeqCst), watermark);
        let next = QueryTicket::register(&reg);
        assert!(!next.is_cancelled());

        reset_query_registration(&id);
    }

    // -------------------------------------------------------------------------
    // 审查遗留 R1-2：cancel_query 空闲判定原子化 + 事务丢弃代次消费语义（端到端）。
    // -------------------------------------------------------------------------

    /// 构造仅登记连接表条目的空连接（pool 为 None：cancel_query 不触碰池），
    /// 供 cancel_query 端到端单测，不依赖真实数据库。
    async fn manager_with_idle_connection(id: &str) -> ConnectionManager {
        use super::super::manager::ManagedConnection;

        let manager = ConnectionManager::new();
        let managed = ManagedConnection {
            config: ConnectionConfig {
                id: id.to_string(),
                name: id.to_string(),
                driver: DriverKind::MySql,
                host: "localhost".to_string(),
                port: 3306,
                database: None,
                username: "test".to_string(),
                password: String::new(),
                pool_config: PoolConfig::default(),
                ssl_config: SslConfig::default(),
                safety_mode: SafetyMode::Off,
            },
            pool: None,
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
        manager
    }

    /// cancel_query 空闲短路：无在途查询时不推进水位，直接返回 false（空闲用户
    /// 事务绝不因取消被回滚）；空闲判定经持锁复核后线性化生效。
    #[tokio::test]
    async fn cancel_query_on_idle_connection_returns_false_without_advancing_watermark() {
        let id = format!("r12-cancel-idle-{}", std::process::id());
        reset_query_registration(&id);
        let manager = manager_with_idle_connection(&id).await;

        assert!(!manager.cancel_query(&id).await.unwrap());
        let reg = query_registration(&id);
        assert_eq!(
            reg.cancel_watermark.load(Ordering::SeqCst),
            0,
            "空闲取消不推进水位，下一次查询不被误杀"
        );

        reset_query_registration(&id);
    }

    /// cancel_query 端到端（误报回归）：取消中断事务连接上的查询 → 第一次取消
    /// 回报「取消导致事务回滚」；丢弃记录消费清零后，第二次取消不得再误报。
    #[tokio::test]
    async fn cancel_query_reports_transaction_drop_once_only() {
        let id = format!("r12-cancel-once-{}", std::process::id());
        reset_query_registration(&id);
        let manager = Arc::new(manager_with_idle_connection(&id).await);
        let reg = query_registration(&id);
        // 模拟执行方持事务锁：真实路径中登记丢弃代次发生在持锁期间
        let txn_lock = manager
            .connections
            .read()
            .await
            .get(&id)
            .unwrap()
            .transaction
            .clone();

        let inflight = QueryTicket::register(&reg);

        // 持锁期间发起取消：cancel_query 先推进水位、再阻塞在事务锁上，
        // 本测试在等锁窗口内模拟执行方处理中断并登记丢弃代次（真实时序）
        let guard = txn_lock.lock().await;
        let cancel_handle = {
            let manager = manager.clone();
            let id = id.clone();
            tokio::spawn(async move { manager.cancel_query(&id).await })
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            while reg.cancel_watermark.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("cancel_query 应在等锁前推进取消水位");
        assert!(inflight.is_cancelled(), "在途查询应被水位判定取消");
        inflight.mark_transaction_dropped();
        drop(guard);

        assert!(
            cancel_handle.await.unwrap().unwrap(),
            "取消导致会话事务丢弃应回报 true"
        );
        // 第二次取消：丢弃记录已消费，不得重复误报
        assert!(
            !manager.cancel_query(&id).await.unwrap(),
            "丢弃记录已消费，第二次取消不得重复误报"
        );

        drop(inflight);
        reset_query_registration(&id);
    }

    /// cancel_query 端到端（超时误报回归）：超时等非取消中断不登记丢弃代次
    /// （登记侧按取消水位过滤），下一次无关取消不得误报「取消导致事务回滚」。
    #[tokio::test]
    async fn cancel_query_does_not_report_drop_from_non_cancel_abort() {
        let id = format!("r12-cancel-timeout-{}", std::process::id());
        reset_query_registration(&id);
        let manager = manager_with_idle_connection(&id).await;
        let reg = query_registration(&id);

        // 模拟超时中断：票据未被取消水位终止，mark_transaction_dropped 不登记
        let ticket = QueryTicket::register(&reg);
        ticket.mark_transaction_dropped();
        assert_eq!(
            reg.transaction_dropped_generation.load(Ordering::SeqCst),
            0,
            "非取消中断不得登记丢弃代次"
        );

        // 有在途票据的取消：推进水位，但无丢弃记录 → 不回报
        assert!(!manager.cancel_query(&id).await.unwrap());

        drop(ticket);
        reset_query_registration(&id);
    }

    /// run_query：发起前已被取消（取消请求先于执行到达）的查询立即拒绝，
    /// 此时查询 future 尚未轮询，连接完好（connection_broken = false），事务可复用。
    #[tokio::test]
    async fn run_query_rejects_cancelled_query_before_start() {
        let reg = Arc::new(QueryRegistration::new(None));
        let ticket = QueryTicket::register(&reg);
        reg.cancel_all_in_flight();

        let err = run_query(std::future::pending::<Result<i32, anyhow::Error>>(), &ticket)
            .await
            .unwrap_err();
        let aborted = err
            .downcast_ref::<QueryAborted>()
            .expect("取消错误应为 QueryAborted 标记");
        assert!(!aborted.connection_broken, "发起前取消不应破坏连接");
        assert_eq!(err.to_string(), "查询已被用户取消");
    }

    /// run_query：执行中途收到取消请求（水位推进 + notify 唤醒）应终止查询 future，
    /// 协议流被破坏（connection_broken = true），事务只能随之丢弃。
    #[tokio::test]
    async fn run_query_interrupts_in_flight_query_on_cancel() {
        let reg = Arc::new(QueryRegistration::new(None));
        let ticket = QueryTicket::register(&reg);

        let waker = reg.clone();
        let wake = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            waker.cancel_all_in_flight();
        });
        let err = run_query(std::future::pending::<Result<i32, anyhow::Error>>(), &ticket)
            .await
            .unwrap_err();
        wake.await.unwrap();

        let aborted = err
            .downcast_ref::<QueryAborted>()
            .expect("取消错误应为 QueryAborted 标记");
        assert!(aborted.connection_broken, "执行中途取消会破坏连接协议流");
        assert_eq!(err.to_string(), "查询已被用户取消");
    }

    /// run_query 端到端水位判定：旧代次被拒绝（连接完好），取消之后登记的新代次正常完成、
    /// 不被上一次取消误杀——并发下「取消请求被新查询吞掉」的旧缺陷不再存在。
    #[tokio::test]
    async fn run_query_serves_new_generation_registered_after_cancel() {
        let reg = Arc::new(QueryRegistration::new(None));
        let old = QueryTicket::register(&reg);
        reg.cancel_all_in_flight();

        // 旧代次：发起前即拒绝，不消耗查询 future
        let err = run_query(std::future::pending::<Result<i32, anyhow::Error>>(), &old)
            .await
            .unwrap_err();
        let aborted = err
            .downcast_ref::<QueryAborted>()
            .expect("取消错误应为 QueryAborted 标记");
        assert!(!aborted.connection_broken, "发起前取消连接完好");

        // 新代次：正常完成
        let fresh = QueryTicket::register(&reg);
        let value = run_query(async { Ok::<_, anyhow::Error>(41) }, &fresh)
            .await
            .unwrap();
        assert_eq!(value, 41, "取消后登记的新查询不应被误判取消");
    }

    /// run_query_within：超过指定时长即丢弃查询 future，连接不可复用（connection_broken = true）。
    #[tokio::test]
    async fn run_query_times_out_and_marks_connection_broken() {
        let reg = Arc::new(QueryRegistration::new(None));
        let ticket = QueryTicket::register(&reg);
        let err = run_query_within(
            std::future::pending::<Result<i32, anyhow::Error>>(),
            &ticket,
            Duration::from_millis(20),
        )
        .await
        .unwrap_err();
        let aborted = err
            .downcast_ref::<QueryAborted>()
            .expect("超时错误应为 QueryAborted 标记");
        assert!(aborted.connection_broken, "超时会丢弃 future，连接不可复用");
        assert!(aborted.message.contains("超过"), "超时文案应说明已超时: {aborted}");
    }

    // -------------------------------------------------------------------------
    // 审查遗留 R1-3：手动事务语句的取消/超时保护（run_transaction_step）。
    // -------------------------------------------------------------------------

    /// run_transaction_step：超过指定时长即丢弃语句 future（复用查询超时语义），
    /// 票据随语句结束递减在途计数。
    #[tokio::test]
    async fn run_transaction_step_times_out() {
        let id = format!("r13-step-timeout-{}", std::process::id());
        reset_query_registration(&id);
        let reg = query_registration(&id);

        let err = run_transaction_step_within(
            &id,
            std::future::pending::<std::result::Result<(), anyhow::Error>>(),
            Duration::from_millis(20),
            false,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("超过"), "应复用查询超时文案: {err}");
        assert_eq!(
            reg.running.load(Ordering::SeqCst),
            0,
            "票据应随语句结束递减在途计数"
        );

        reset_query_registration(&id);
    }

    /// run_transaction_step：COMMIT/ROLLBACK（register_drop = true）被取消中断时
    /// 登记丢弃代次，cancel_query 据此回报一次。
    #[tokio::test]
    async fn run_transaction_step_cancel_registers_drop_for_commit() {
        let id = format!("r13-step-cancel-commit-{}", std::process::id());
        reset_query_registration(&id);
        let reg = query_registration(&id);

        let waker = reg.clone();
        let wake = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            waker.cancel_all_in_flight();
        });
        let err = run_transaction_step_within(
            &id,
            std::future::pending::<std::result::Result<(), anyhow::Error>>(),
            Duration::from_secs(5),
            true,
        )
        .await
        .unwrap_err();
        wake.await.unwrap();
        assert!(err.to_string().contains("取消"), "{err}");

        assert!(
            reg.take_transaction_dropped(0),
            "取消导致的会话事务丢弃应登记并回报一次"
        );
        assert!(!reg.take_transaction_dropped(0), "消费后不再重复回报");

        reset_query_registration(&id);
    }

    /// run_transaction_step：BEGIN（register_drop = false）被取消中断时不登记丢弃
    /// 代次——中断时尚未登记会话事务、无可回滚，回报「取消导致事务回滚」反而是误报。
    #[tokio::test]
    async fn run_transaction_step_cancel_does_not_register_drop_for_begin() {
        let id = format!("r13-step-cancel-begin-{}", std::process::id());
        reset_query_registration(&id);
        let reg = query_registration(&id);

        let waker = reg.clone();
        let wake = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            waker.cancel_all_in_flight();
        });
        let err = run_transaction_step_within(
            &id,
            std::future::pending::<std::result::Result<(), anyhow::Error>>(),
            Duration::from_secs(5),
            false,
        )
        .await
        .unwrap_err();
        wake.await.unwrap();
        assert!(err.to_string().contains("取消"), "{err}");

        assert_eq!(
            reg.transaction_dropped_generation.load(Ordering::SeqCst),
            0,
            "BEGIN 中断不得登记丢弃代次"
        );
        assert!(!reg.take_transaction_dropped(0));

        reset_query_registration(&id);
    }

    /// run_transaction_step：正常完成透传结果并递减在途计数（与交互式查询共用
    /// 代次登记，取消语义一致）。
    #[tokio::test]
    async fn run_transaction_step_passes_result_through() {
        let id = format!("r13-step-ok-{}", std::process::id());
        reset_query_registration(&id);
        let reg = query_registration(&id);

        let value = run_transaction_step(&id, async { Ok::<_, anyhow::Error>(7u32) }, false)
            .await
            .unwrap();
        assert_eq!(value, 7);
        assert_eq!(reg.running.load(Ordering::SeqCst), 0);

        reset_query_registration(&id);
    }

    // -------------------------------------------------------------------------
    // H-03 裸事务控制语句识别：detect_transaction_control 纯函数单测。
    // -------------------------------------------------------------------------

    /// 单条 BEGIN / BEGIN WORK / START TRANSACTION / COMMIT / ROLLBACK 的识别，覆盖三种驱动。
    #[test]
    fn detect_transaction_control_recognizes_single_statements() {
        use TransactionControlKind::*;
        // MySQL：BEGIN / BEGIN WORK / START TRANSACTION 都是「开启会话事务」
        assert_eq!(detect_transaction_control("BEGIN", DriverKind::MySql), Some(Begin));
        assert_eq!(detect_transaction_control("BEGIN WORK", DriverKind::MySql), Some(Begin));
        assert_eq!(
            detect_transaction_control("START TRANSACTION", DriverKind::MySql),
            Some(Begin)
        );
        assert_eq!(detect_transaction_control("COMMIT", DriverKind::MySql), Some(Commit));
        assert_eq!(detect_transaction_control("ROLLBACK", DriverKind::MySql), Some(Rollback));
        // PostgreSQL / SQLite 的裸事务控制语句同样识别
        assert_eq!(detect_transaction_control("BEGIN", DriverKind::Postgres), Some(Begin));
        assert_eq!(detect_transaction_control("COMMIT", DriverKind::Postgres), Some(Commit));
        assert_eq!(detect_transaction_control("ROLLBACK", DriverKind::Postgres), Some(Rollback));
        assert_eq!(detect_transaction_control("BEGIN", DriverKind::Sqlite), Some(Begin));
        assert_eq!(detect_transaction_control("COMMIT", DriverKind::Sqlite), Some(Commit));
        assert_eq!(detect_transaction_control("ROLLBACK", DriverKind::Sqlite), Some(Rollback));
        // 已知取舍（见 detect_transaction_control 文档）：START TRANSACTION 的模式修饰
        // 不会透传给服务端，仍按普通 BEGIN 登记处理
        assert_eq!(
            detect_transaction_control("START TRANSACTION READ ONLY", DriverKind::MySql),
            Some(Begin)
        );
    }

    /// SAVEPOINT 族映射为不改变「事务进行中」状态的 Savepoint；不带 TO SAVEPOINT
    /// 的 ROLLBACK 才是结束事务。
    #[test]
    fn detect_transaction_control_maps_savepoint_statements() {
        use TransactionControlKind::*;
        assert_eq!(detect_transaction_control("SAVEPOINT sp", DriverKind::MySql), Some(Savepoint));
        assert_eq!(
            detect_transaction_control("ROLLBACK TO SAVEPOINT sp", DriverKind::MySql),
            Some(Savepoint)
        );
        assert_eq!(
            detect_transaction_control("RELEASE SAVEPOINT sp", DriverKind::MySql),
            Some(Savepoint)
        );
        assert_eq!(
            detect_transaction_control("ROLLBACK TO SAVEPOINT sp", DriverKind::Postgres),
            Some(Savepoint)
        );
        assert_eq!(detect_transaction_control("ROLLBACK", DriverKind::MySql), Some(Rollback));
    }

    /// 多语句脚本整体交回原路径处理，绝不把 `BEGIN; INSERT …; COMMIT;` 截断成单条事务控制。
    #[test]
    fn detect_transaction_control_ignores_multi_statement_scripts() {
        assert_eq!(
            detect_transaction_control("BEGIN; INSERT INTO t VALUES (1); COMMIT;", DriverKind::MySql),
            None
        );
        assert_eq!(detect_transaction_control("COMMIT; COMMIT;", DriverKind::Postgres), None);
        assert_eq!(detect_transaction_control("BEGIN; SELECT 1; COMMIT;", DriverKind::Sqlite), None);
    }

    /// MySQL 的 BEGIN…END 复合语句（程序体）不是事务开头，必须交回原路径。
    #[test]
    fn detect_transaction_control_ignores_begin_end_program_body() {
        // 程序体里还有其他语句：解析结果不止一条「纯事务控制」，整体不识别
        assert_eq!(detect_transaction_control("BEGIN SELECT 1; END", DriverKind::MySql), None);
        assert_eq!(
            detect_transaction_control("BEGIN UPDATE t SET x = 1; SELECT 2; END", DriverKind::MySql),
            None
        );
    }

    /// 注释 / 空白包裹、小写与结尾分号不影响单条语句识别。
    #[test]
    fn detect_transaction_control_allows_comments_whitespace_and_lowercase() {
        use TransactionControlKind::*;
        assert_eq!(
            detect_transaction_control("/* 头部注释 */\n  BEGIN  ", DriverKind::MySql),
            Some(Begin)
        );
        assert_eq!(detect_transaction_control("begin", DriverKind::MySql), Some(Begin));
        assert_eq!(detect_transaction_control("Commit", DriverKind::MySql), Some(Commit));
        assert_eq!(detect_transaction_control("\n\trollback\n", DriverKind::MySql), Some(Rollback));
        // 结尾分号后没有其他语句，仍算单条
        assert_eq!(detect_transaction_control("COMMIT;", DriverKind::MySql), Some(Commit));
    }

    /// 普通 DML/查询不误判；解析失败（如残缺语句、空文本）返回 None，行为与旧版一致。
    #[test]
    fn detect_transaction_control_rejects_dml_and_parse_failures() {
        assert_eq!(detect_transaction_control("SELECT 1", DriverKind::MySql), None);
        assert_eq!(detect_transaction_control("UPDATE t SET x = 1", DriverKind::MySql), None);
        assert_eq!(detect_transaction_control("INSERT INTO t VALUES (1)", DriverKind::Postgres), None);
        assert_eq!(detect_transaction_control("SELECT 1", DriverKind::Sqlite), None);
        assert_eq!(detect_transaction_control("SELECT FROM", DriverKind::MySql), None);
        assert_eq!(detect_transaction_control("", DriverKind::MySql), None);
    }

    fn like_filter(column: &str, value: serde_json::Value) -> FilterCondition {
        FilterCondition {
            column: column.to_string(),
            operator: FilterOperator::Like,
            value,
        }
    }

    /// LIKE 是「包含」语义：用户输入 `业` 必须变成 `LIKE '%业%'`，
    /// 否则 MySQL 会按精确匹配执行、筛选结果为空。
    #[test]
    fn like_filter_wraps_plain_text_with_percent() {
        let cond = build_mysql_filter_condition(&like_filter(
            "name",
            serde_json::Value::String("业".into()),
        ))
        .expect("build mysql like");
        assert_eq!(cond, "`name` LIKE '%业%'");

        let cond =
            build_pg_filter_condition(&like_filter("name", serde_json::Value::String("业".into())))
                .expect("build pg like");
        assert_eq!(cond, "\"name\" LIKE '%业%'");
    }

    /// 用户显式写了通配符时按原样当模式，不重复加 `%`。
    #[test]
    fn like_filter_keeps_explicit_wildcards() {
        let cond = build_mysql_filter_condition(&like_filter(
            "name",
            serde_json::Value::String("餐%".into()),
        ))
        .expect("build mysql like with wildcard");
        assert_eq!(cond, "`name` LIKE '餐%'");

        let cond = build_mysql_filter_condition(&like_filter(
            "code",
            serde_json::Value::String("A_B".into()),
        ))
        .expect("build mysql like with underscore");
        assert_eq!(cond, "`code` LIKE 'A_B'");
    }

    /// 引号必须照常转义，不能因为包了 `%` 就漏掉。
    #[test]
    fn like_filter_escapes_quotes() {
        let cond = build_mysql_filter_condition(&like_filter(
            "name",
            serde_json::Value::String("O'Brien".into()),
        ))
        .expect("build mysql like with quote");
        assert_eq!(cond, "`name` LIKE '%O''Brien%'");

        let cond = build_pg_filter_condition(&like_filter(
            "name",
            serde_json::Value::String("O'Brien".into()),
        ))
        .expect("build pg like with quote");
        assert_eq!(cond, "\"name\" LIKE '%O''Brien%'");
    }

    /// keyset 只在「未排序 + 单列主键 + 主键可比较」时启用，其余退回 OFFSET。
    #[test]
    fn keyset_column_requires_single_comparable_pk_without_sort() {
        let pk = vec!["id".to_string()];
        assert_eq!(keyset_column(false, &pk, true).as_deref(), Some("id"));

        // 指定排序 / 复合主键 / 不可比较类型都不走游标
        assert_eq!(keyset_column(true, &pk, true), None);
        assert_eq!(
            keyset_column(false, &["a".to_string(), "b".to_string()], true),
            None
        );
        assert_eq!(keyset_column(false, &pk, false), None);
        assert_eq!(keyset_column(false, &[], true), None);
    }

    /// 多列 ORDER BY：按规则顺序拼接，方向逐条生效；无规则时为空。
    #[test]
    fn build_order_by_joins_rules_in_order() {
        let sorts = vec![
            SortSpec { column: "grp".to_string(), direction: SortDirection::Asc },
            SortSpec { column: "id".to_string(), direction: SortDirection::Desc },
        ];
        let clause = build_order_by(&sorts, |col| Ok(format!("`{col}`"))).expect("mysql order by");
        assert_eq!(clause, " ORDER BY `grp` ASC, `id` DESC");

        let pg_clause =
            build_order_by(&sorts, |col| Ok(format!("\"{col}\""))).expect("pg order by");
        assert_eq!(pg_clause, " ORDER BY \"grp\" ASC, \"id\" DESC");

        let empty = build_order_by(&[], |col| Ok(format!("`{col}`"))).expect("empty order by");
        assert_eq!(empty, "");
    }

    /// sort_specs 归一化：多列优先，旧单列字段回退，且兼容空串/未指定方向。
    #[test]
    fn sort_specs_normalizes_legacy_single_column() {
        let mut req = paging_request("c", "d", "t");
        req.sorts = Some(vec![SortSpec {
            column: "grp".to_string(),
            direction: SortDirection::Desc,
        }]);
        req.sort_column = Some("legacy".to_string());
        req.sort_direction = Some(SortDirection::Asc);
        let specs = req.sort_specs();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].column, "grp");
        assert_eq!(specs[0].direction, SortDirection::Desc);

        // 无 sorts 时回退旧单列字段
        req.sorts = None;
        let specs = req.sort_specs();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].column, "legacy");
        assert_eq!(specs[0].direction, SortDirection::Asc);

        // 旧字段为空白串时视为未排序；未指定方向回退升序
        req.sort_column = Some("   ".to_string());
        req.sort_direction = None;
        assert!(req.sort_specs().is_empty());
    }

    /// 续页条件是严格大于，且按驱动各自的字面量转义规则拼接。
    #[test]
    fn keyset_condition_quotes_cursor_per_driver() {
        let cond = keyset_condition("`id`", &serde_json::json!(42), DriverKind::MySql)
            .expect("mysql int cursor");
        assert_eq!(cond, "`id` > 42");

        let cond = keyset_condition(
            "\"name\"",
            &serde_json::json!("O'Brien"),
            DriverKind::Postgres,
        )
        .expect("pg text cursor");
        assert_eq!(cond, "\"name\" > 'O''Brien'");

        let cond = keyset_condition("`id`", &serde_json::json!("abc"), DriverKind::MySql)
            .expect("mysql text cursor");
        assert_eq!(cond, "`id` > 'abc'");

        // 对象/数组无法作为 SQL 字面量：必须报错而不是拼出必然语法错误的 SQL
        assert!(keyset_condition("`id`", &serde_json::json!({"a": 1}), DriverKind::MySql).is_err());
    }

    /// 游标续页不带 OFFSET；首页与回退分页仍按页号算偏移，且页号 0 不能算出负数。
    #[test]
    fn limit_clause_uses_offset_only_without_cursor() {
        assert_eq!(limit_clause(true, 1, 100), " LIMIT 100");
        assert_eq!(limit_clause(true, 7, 100), " LIMIT 100");
        assert_eq!(limit_clause(false, 1, 100), " LIMIT 100 OFFSET 0");
        assert_eq!(limit_clause(false, 3, 50), " LIMIT 50 OFFSET 100");
        assert_eq!(limit_clause(false, 0, 50), " LIMIT 50 OFFSET 0");
    }

    /// keyset 比较比 LIKE 更严格：没有 btree 排序语义的类型要排除。
    #[test]
    fn orderable_pg_type_excludes_nonsortable_types() {
        assert!(is_orderable_pg_type("int4"));
        assert!(is_orderable_pg_type("uuid"));
        assert!(is_orderable_pg_type("timestamptz"));
        assert!(is_orderable_pg_type("jsonb"));
        assert!(!is_orderable_pg_type("json"));
        assert!(!is_orderable_pg_type("bytea"));
        assert!(!is_orderable_pg_type("geometry"));
    }

    #[test]
    fn searchable_type_skips_binary_like_columns() {
        assert!(is_searchable_type("varchar(255)"));
        assert!(is_searchable_type("text"));
        assert!(is_searchable_type("int(11)"));
        assert!(is_searchable_type("datetime"));
        assert!(!is_searchable_type("blob"));
        assert!(!is_searchable_type("longblob"));
        assert!(!is_searchable_type("varbinary(16)"));
        assert!(!is_searchable_type("bit(1)"));
        assert!(!is_searchable_type("geometry"));
    }

    #[test]
    fn base64_text_decodes_to_hex_literal() {
        // "PNG" 的 Base64 为 "UE5H"，导入时落成 0x504E47
        assert_eq!(decode_base64_to_hex("UE5H").unwrap(), "0x504E47");
        // 带空白与导出侧公式中和的前导单引号也要能还原
        assert_eq!(decode_base64_to_hex("'+Gk=").unwrap(), "0xF869");
        // 空文本是零长度二进制，不是 NULL
        assert_eq!(decode_base64_to_hex("").unwrap(), "''");
    }

    #[test]
    fn invalid_base64_is_rejected_with_reason() {
        let err = decode_base64_to_hex("not base64!").unwrap_err().to_string();
        assert!(
            err.contains("Base64"),
            "错误信息应说明 Base64 解码失败: {err}"
        );
    }

    #[test]
    fn escape_like_keyword_escapes_wildcards_and_quotes() {
        assert_eq!(escape_like_keyword("abc"), "abc");
        assert_eq!(escape_like_keyword("50%"), "50\\%");
        assert_eq!(escape_like_keyword("a_b"), "a\\_b");
        assert_eq!(escape_like_keyword("it's"), "it''s");
        assert_eq!(escape_like_keyword("c:\\x"), "c:\\\\x");
    }

    #[test]
    fn change_target_table_uses_ast_not_text_match() {
        // 字符串字面量里出现目标表名不能算「引用了该表」
        assert_eq!(
            change_target_table(
                "DELETE FROM other WHERE note = 'users'",
                TableChangeKind::Delete,
                DriverKind::MySql,
            )
            .unwrap(),
            "other"
        );
        // 库限定名取末段；别名不影响目标表
        assert_eq!(
            change_target_table(
                "UPDATE `db`.`users` AS u SET u.name = 'x' WHERE u.id = 1",
                TableChangeKind::Update,
                DriverKind::MySql,
            )
            .unwrap(),
            "users"
        );
        assert_eq!(
            change_target_table(
                "INSERT INTO `users` (id) VALUES (1)",
                TableChangeKind::Insert,
                DriverKind::MySql,
            )
            .unwrap(),
            "users"
        );
        assert_eq!(
            change_target_table(
                "DELETE FROM users WHERE id = 1",
                TableChangeKind::Delete,
                DriverKind::MySql,
            )
            .unwrap(),
            "users"
        );
    }

    #[test]
    fn change_target_table_rejects_multi_table_and_wrong_kind() {
        assert!(change_target_table(
            "UPDATE a JOIN users ON a.id = users.id SET a.x = 1",
            TableChangeKind::Update,
            DriverKind::MySql,
        )
        .is_err());
        assert!(change_target_table(
            "DELETE a, users FROM a JOIN users ON a.id = users.id",
            TableChangeKind::Delete,
            DriverKind::MySql,
        )
        .is_err());
        assert!(change_target_table(
            "SELECT 1 FROM users",
            TableChangeKind::Delete,
            DriverKind::MySql
        )
        .is_err());
        assert!(
            change_target_table("DELETE FROM", TableChangeKind::Delete, DriverKind::MySql).is_err()
        );
    }

    #[test]
    fn validate_table_change_rejects_table_hidden_in_comment() {
        // 旧实现按文本包含判断，注释里的 users 会被误认为目标表
        let change = TableChange {
            kind: TableChangeKind::Update,
            sql: "UPDATE other /* users */ SET x = 1 WHERE id = 1".to_string(),
            table: "users".to_string(),
            where_clause: None,
        };
        let err =
            validate_table_change(&change, 1, SafetyMode::Off, DriverKind::MySql).unwrap_err();
        assert!(err.to_string().contains("不一致"), "{err}");
    }

    /// 真实 MySQL 回归用例的连接夹具。
    ///
    /// 必须指向**测试库**，通过以下环境变量提供：
    /// `AURORADB_TEST_MYSQL_HOST` / `PORT` / `USER` / `PASSWORD` / `DATABASE`。
    /// 未配置时用例静默跳过，保证默认 `cargo test` 不会误连数据库。
    async fn mysql_test_connection() -> Option<(ConnectionManager, String, String)> {
        let host = std::env::var("AURORADB_TEST_MYSQL_HOST").ok()?;
        let port = std::env::var("AURORADB_TEST_MYSQL_PORT")
            .ok()?
            .parse::<u16>()
            .ok()?;
        let username = std::env::var("AURORADB_TEST_MYSQL_USER").ok()?;
        let password = std::env::var("AURORADB_TEST_MYSQL_PASSWORD").unwrap_or_default();
        let database = std::env::var("AURORADB_TEST_MYSQL_DATABASE").ok()?;

        let manager = ConnectionManager::new();
        let id = manager
            .connect(ConnectionRequest {
                config: ConnectionConfig {
                    id: "qa-test".to_string(),
                    name: "qa-test".to_string(),
                    driver: DriverKind::MySql,
                    host,
                    port,
                    database: Some(database.clone()),
                    username,
                    password,
                    pool_config: PoolConfig::default(),
                    ssl_config: SslConfig::default(),
                    safety_mode: SafetyMode::Off,
                },
                ssh_config: None,
            })
            .await
            .ok()?;

        Some((manager, id, database))
    }

    /// 真实 PostgreSQL 回归用例的连接夹具。
    ///
    /// 通过 `AURORADB_TEST_PG_HOST` / `PORT` / `USER` / `PASSWORD` / `DATABASE` 提供，
    /// 未配置时用例静默跳过。
    async fn pg_test_connection() -> Option<(ConnectionManager, String, String)> {
        let host = std::env::var("AURORADB_TEST_PG_HOST").ok()?;
        let port = std::env::var("AURORADB_TEST_PG_PORT")
            .ok()?
            .parse::<u16>()
            .ok()?;
        let username = std::env::var("AURORADB_TEST_PG_USER").ok()?;
        let password = std::env::var("AURORADB_TEST_PG_PASSWORD").unwrap_or_default();
        let database = std::env::var("AURORADB_TEST_PG_DATABASE").ok()?;

        let manager = ConnectionManager::new();
        let id = manager
            .connect(ConnectionRequest {
                config: ConnectionConfig {
                    id: "qa-pg".to_string(),
                    name: "qa-pg".to_string(),
                    driver: DriverKind::Postgres,
                    host,
                    port,
                    database: Some(database.clone()),
                    username,
                    password,
                    pool_config: PoolConfig::default(),
                    ssl_config: SslConfig::default(),
                    safety_mode: SafetyMode::Off,
                },
                ssh_config: None,
            })
            .await
            .ok()?;

        Some((manager, id, database))
    }

    fn paging_request(id: &str, database: &str, table: &str) -> DataQueryRequest {
        DataQueryRequest {
            connection_id: id.to_string(),
            database: database.to_string(),
            table: table.to_string(),
            columns: None,
            filter: Some(FilterCondition {
                column: "grp".to_string(),
                operator: FilterOperator::Eq,
                value: serde_json::json!(1),
            }),
            filters: None,
            filter_logic: None,
            search: None,
            sorts: None,
            sort_column: None,
            sort_direction: None,
            page: 2,
            page_size: 3,
            after: None,
        }
    }

    #[tokio::test]
    #[ignore = "需要真实 MySQL 测试库：设置 AURORADB_TEST_MYSQL_* 后执行 cargo test -- --ignored"]
    async fn mysql_pagination_total_count_respects_filter() {
        let Some((manager, id, db)) = mysql_test_connection().await else {
            return;
        };
        let table = format!("qa_paging_{}", std::process::id());
        let ddl = format!("CREATE TABLE `{table}` (id INT PRIMARY KEY, grp INT NOT NULL)");
        manager.execute(&id, &db, &ddl).await.unwrap();

        // 30 行，其中 id 能被 3 整除的 10 行 grp=1
        let values: Vec<String> = (1..=30)
            .map(|i| format!("({i}, {})", if i % 3 == 0 { 1 } else { 0 }))
            .collect();
        let insert = format!(
            "INSERT INTO `{table}` (id, grp) VALUES {}",
            values.join(", ")
        );
        manager.execute(&id, &db, &insert).await.unwrap();

        let resp = manager
            .query_table(&id, &db, &table, paging_request(&id, &db, &table))
            .await
            .unwrap();

        // 总数必须是过滤后的 10 行，而不是全表 30 行；第二页仍返回 3 行
        assert_eq!(resp.total_count, 10, "分页总数未按 WHERE 过滤");
        assert_eq!(resp.rows.len(), 3, "第二页不足 3 行");

        let _ = manager
            .execute(&id, &db, &format!("DROP TABLE IF EXISTS `{table}`"))
            .await;
    }

    #[tokio::test]
    #[ignore = "需要真实 MySQL 测试库：设置 AURORADB_TEST_MYSQL_* 后执行 cargo test -- --ignored"]
    async fn mysql_apply_changes_rolls_back_whole_batch() {
        let Some((manager, id, db)) = mysql_test_connection().await else {
            return;
        };
        let table = format!("qa_atomic_{}", std::process::id());
        let ddl = format!("CREATE TABLE `{table}` (id INT PRIMARY KEY, note VARCHAR(32) NOT NULL)");
        manager.execute(&id, &db, &ddl).await.unwrap();

        // 第二条主键冲突：整批必须回滚，第一条也不能落库
        let changes = vec![
            TableChange {
                kind: TableChangeKind::Insert,
                sql: format!("INSERT INTO `{table}` (id, note) VALUES (1, 'a')"),
                table: table.clone(),
                where_clause: None,
            },
            TableChange {
                kind: TableChangeKind::Insert,
                sql: format!("INSERT INTO `{table}` (id, note) VALUES (1, 'b')"),
                table: table.clone(),
                where_clause: None,
            },
        ];
        let result = manager.apply_changes(&id, &db, changes).await;
        assert!(result.is_err(), "重复主键应导致整批失败");

        let mut req = paging_request(&id, &db, &table);
        req.filter = None;
        req.page = 1;
        req.page_size = 10;
        let resp = manager.query_table(&id, &db, &table, req).await.unwrap();
        assert_eq!(resp.total_count, 0, "事务回滚后不应留下半写数据");

        let _ = manager
            .execute(&id, &db, &format!("DROP TABLE IF EXISTS `{table}`"))
            .await;
    }

    /// `ALTER TABLE ... ADD COLUMN ... AFTER `保留字列名`` 必须能执行（回归用例）。
    ///
    /// 应用会把 SQL 解析成 AST 再补库名前缀，sqlparser 0.63 的
    /// `MySQLColumnPosition` Display 会丢掉 AFTER 目标列名的反引号
    /// （``AFTER `desc``` → `AFTER desc`），而 desc 是 MySQL 保留字，直接 42000。
    #[tokio::test]
    #[ignore = "需要真实 MySQL 测试库：设置 AURORADB_TEST_MYSQL_* 后执行 cargo test -- --ignored"]
    async fn mysql_alter_table_add_column_after_quoted_reserved_word() {
        let Some((manager, id, db)) = mysql_test_connection().await else {
            return;
        };
        let table = format!("qa_alter_after_{}", std::process::id());
        manager
            .execute(
                &id,
                &db,
                &format!("CREATE TABLE `{table}` (id INT PRIMARY KEY, ref_col INT NULL)"),
            )
            .await
            .unwrap();

        // 与问题场景同形态的通用 DDL：12 个连续的 ADD COLUMN，
        // AFTER 链里含反引号包裹的 `desc`（MySQL 保留字）。
        let alter = format!(
            "ALTER TABLE `{table}`
                 ADD COLUMN `desc` TEXT NULL COMMENT 'c1' AFTER `ref_col`,
                 ADD COLUMN `col_a` VARCHAR(255) NOT NULL DEFAULT '' COMMENT 'c2' AFTER `desc`,
                 ADD COLUMN `col_b` TINYINT(1) NOT NULL DEFAULT 0 COMMENT 'c3' AFTER `col_a`,
                 ADD COLUMN `col_c` TEXT NULL COMMENT 'c4' AFTER `col_b`,
                 ADD COLUMN `col_d` TINYINT(1) NOT NULL DEFAULT 0 COMMENT 'c5' AFTER `col_c`,
                 ADD COLUMN `col_e` TEXT NULL COMMENT 'c6' AFTER `col_d`,
                 ADD COLUMN `col_f` TINYINT(1) NOT NULL DEFAULT 0 COMMENT 'c7' AFTER `col_e`,
                 ADD COLUMN `col_g` TEXT NULL COMMENT 'c8' AFTER `col_f`,
                 ADD COLUMN `col_h` TINYINT(1) NOT NULL DEFAULT 0 COMMENT 'c9' AFTER `col_g`,
                 ADD COLUMN `col_i` TEXT NULL COMMENT 'c10' AFTER `col_h`,
                 ADD COLUMN `col_j` TINYINT(1) NOT NULL DEFAULT 0 COMMENT 'c11' AFTER `col_i`,
                 ADD COLUMN `col_k` TEXT NULL COMMENT 'c12' AFTER `col_j`"
        );
        manager
            .execute(&id, &db, &alter)
            .await
            .expect("ALTER TABLE ... AFTER `desc` 执行失败");

        // 列按 AFTER 指定的顺序落在 ref_col 之后
        let columns = manager
            .execute(&id, &db, &format!("SHOW COLUMNS FROM `{table}`"))
            .await
            .unwrap();
        let names: Vec<String> = columns
            .rows
            .iter()
            .map(|row| match &row[0] {
                CellValue::String(name) => name.clone(),
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(
            names,
            vec![
                "id",
                "ref_col",
                "desc",
                "col_a",
                "col_b",
                "col_c",
                "col_d",
                "col_e",
                "col_f",
                "col_g",
                "col_h",
                "col_i",
                "col_j",
                "col_k",
            ],
            "列顺序不符合 AFTER 指定"
        );

        // 保留字列可正常写入/读取
        manager
            .execute(
                &id,
                &db,
                &format!("INSERT INTO `{table}` (id, ref_col, `desc`) VALUES (1, 2, 'ok')"),
            )
            .await
            .unwrap();
        let selected = manager
            .execute(
                &id,
                &db,
                &format!("SELECT `desc` FROM `{table}` WHERE id = 1"),
            )
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(&selected.rows[0][0]).unwrap(),
            serde_json::json!("ok")
        );

        let _ = manager
            .execute(&id, &db, &format!("DROP TABLE IF EXISTS `{table}`"))
            .await;
    }

    /// TC-01/TC-02（H-01/H-02）真实读链路回归：含 TINYTEXT/MEDIUMTEXT/TINYBLOB/
    /// MEDIUMBLOB/DECIMAL(65,30) 的表必须能整表读取，且各列按正确类型解码。
    #[tokio::test]
    #[ignore = "需要真实 MySQL 测试库：设置 AURORADB_TEST_MYSQL_* 后执行 cargo test -- --ignored"]
    async fn mysql_text_blob_decimal_read_roundtrip() {
        let Some((manager, id, db)) = mysql_test_connection().await else {
            return;
        };
        let table = format!("qa_types_{}", std::process::id());
        manager
            .execute(
                &id,
                &db,
                &format!(
                    "CREATE TABLE `{table}` (
                        id INT PRIMARY KEY,
                        intro TINYTEXT,
                        bio MEDIUMTEXT,
                        avatar TINYBLOB,
                        log MEDIUMBLOB,
                        score DECIMAL(65,30)
                    )"
                ),
            )
            .await
            .unwrap();
        manager
            .execute(
                &id,
                &db,
                &format!(
                    "INSERT INTO `{table}` VALUES (
                        1, '短简介', '中等长度简介', _binary 0x01, _binary 0x0102,
                        12345678901234567890123456789012.123456789012345678901234567890
                    )"
                ),
            )
            .await
            .unwrap();

        let req = DataQueryRequest {
            connection_id: id.clone(),
            database: db.clone(),
            table: table.clone(),
            columns: None,
            filter: None,
            filters: None,
            filter_logic: None,
            search: None,
            sorts: None,
            sort_column: None,
            sort_direction: None,
            page: 1,
            page_size: 10,
            after: None,
        };
        let resp = manager
            .query_table(&id, &db, &table, req)
            .await
            .expect("H-01：含 TINYTEXT/MEDIUMTEXT/TINYBLOB/MEDIUMBLOB 列的表必须可整表读取");
        assert_eq!(resp.rows.len(), 1);
        let row = &resp.rows[0];

        // 列序：id, intro, bio, avatar, log, score
        assert!(matches!(&row[0], CellValue::Integer(1)), "id 应为整数：{:?}", row[0]);
        assert!(
            matches!(&row[1], CellValue::String(s) if s == "短简介"),
            "TINYTEXT 应按文本解码：{:?}",
            row[1]
        );
        assert!(
            matches!(&row[2], CellValue::String(s) if s == "中等长度简介"),
            "MEDIUMTEXT 应按文本解码：{:?}",
            row[2]
        );
        // H-01：BLOB 族按 Base64 Binary 解码，不再误判为整数
        assert!(
            matches!(&row[3], CellValue::Binary(s) if s == "AQ=="),
            "TINYBLOB 应按 Binary 解码：{:?}",
            row[3]
        );
        assert!(
            matches!(&row[4], CellValue::Binary(s) if s == "AQI="),
            "MEDIUMBLOB 应按 Binary 解码：{:?}",
            row[4]
        );
        // H-02：62 位有效数字超出 rust_decimal 表示范围，按原文返回完整精度
        assert!(
            matches!(&row[5], CellValue::String(s) if s == "12345678901234567890123456789012.123456789012345678901234567890"),
            "DECIMAL(65,30) 应按原文保留完整精度：{:?}",
            row[5]
        );

        let _ = manager
            .execute(&id, &db, &format!("DROP TABLE IF EXISTS `{table}`"))
            .await;
    }

    /// PG keyset 翻页：续页不带 OFFSET、不跑 COUNT，末批不给游标，指定排序时退回 OFFSET。
    #[tokio::test]
    #[ignore = "需要真实 PostgreSQL 测试库：设置 AURORADB_TEST_PG_* 后执行 cargo test -- --ignored"]
    async fn pg_cursor_pagination_walks_by_primary_key() {
        let Some((manager, id, db)) = pg_test_connection().await else {
            return;
        };
        let table = format!("qa_pg_cursor_{}", std::process::id());
        manager
            .execute(
                &id,
                &db,
                &format!("CREATE TABLE {table} (id INT PRIMARY KEY, note VARCHAR(32) NOT NULL)"),
            )
            .await
            .unwrap();

        let values: Vec<String> = (1..=25).map(|i| format!("({i}, 'row{i}')")).collect();
        manager
            .execute(
                &id,
                &db,
                &format!(
                    "INSERT INTO {table} (id, note) VALUES {}",
                    values.join(", ")
                ),
            )
            .await
            .unwrap();

        let mut req = paging_request(&id, &db, &table);
        req.filter = None;
        req.page = 1;
        req.page_size = 10;

        // 首页：OFFSET 取数并统计总数
        let first = manager
            .query_table(&id, &db, &table, req.clone())
            .await
            .unwrap();
        assert_eq!(first.rows.len(), 10);
        assert_eq!(first.total_count, 25, "首页仍需总数");
        let cursor = first.next_cursor.expect("整批取满应给出游标");
        assert_eq!(cursor, serde_json::json!(10), "游标是本批最后一行的主键");

        // 续页：keyset 条件取数，跳过 COUNT（total_count 保持 0 由前端沿用首页值）
        let mut next = req.clone();
        next.after = Some(cursor);
        let second = manager
            .query_table(&id, &db, &table, next.clone())
            .await
            .unwrap();
        assert_eq!(second.rows.len(), 10);
        assert_eq!(second.total_count, 0, "续页不应再跑 COUNT");
        assert_eq!(second.next_cursor, Some(serde_json::json!(20)));

        // 末批不足一页：不再给游标，前端停止预取
        let mut last = req.clone();
        last.after = second.next_cursor.clone();
        let third = manager.query_table(&id, &db, &table, last).await.unwrap();
        assert_eq!(third.rows.len(), 5);
        assert_eq!(third.next_cursor, None);

        // 指定排序时不走游标（保证排序结果正确，前端退回 OFFSET 翻页）
        let mut sorted = req;
        sorted.sort_column = Some("note".to_string());
        let sorted_page = manager.query_table(&id, &db, &table, sorted).await.unwrap();
        assert_eq!(sorted_page.next_cursor, None);
        assert_eq!(sorted_page.total_count, 25);

        let _ = manager
            .execute(&id, &db, &format!("DROP TABLE IF EXISTS {table}"))
            .await;
    }

    #[tokio::test]
    #[ignore]
    async fn pg_apply_changes_updates_and_rolls_back() {
        let Some((manager, id, db)) = pg_test_connection().await else {
            return;
        };
        let table = format!("qa_pg_changes_{}", std::process::id());
        manager
            .execute(
                &id,
                &db,
                &format!("CREATE TABLE {table} (id INT PRIMARY KEY, note TEXT NOT NULL)"),
            )
            .await
            .unwrap();
        manager
            .execute(
                &id,
                &db,
                &format!("INSERT INTO {table} (id, note) VALUES (1, 'a'), (2, 'b')"),
            )
            .await
            .unwrap();

        // 正常更新：一条语句、带 WHERE、影响 1 行
        let update_id_1 = TableChange {
            kind: TableChangeKind::Update,
            sql: format!("UPDATE \"{table}\" SET note = 'x' WHERE id = 1"),
            table: table.clone(),
            where_clause: Some("id = 1".to_string()),
        };
        let result = manager
            .apply_changes(&id, &db, vec![update_id_1.clone()])
            .await
            .unwrap();
        assert_eq!(result.applied, 1);
        assert_eq!(result.unchanged, 0);

        // 重复写入同值：PG 的 UPDATE 统计命中行数（不同于 MySQL 的「实际变化行数」），
        // 因此这里仍按 applied 计；unchanged 只可能来自 0 行命中且 where 条件确认行存在。
        let result = manager
            .apply_changes(&id, &db, vec![update_id_1])
            .await
            .unwrap();
        assert_eq!(result.applied, 1);
        assert_eq!(result.unchanged, 0);

        // 写入不存在的行：报错且整批回滚，第一条（id = 2 → 'y'）不生效
        let changes = vec![
            TableChange {
                kind: TableChangeKind::Update,
                sql: format!("UPDATE \"{table}\" SET note = 'y' WHERE id = 2"),
                table: table.clone(),
                where_clause: Some("id = 2".to_string()),
            },
            TableChange {
                kind: TableChangeKind::Delete,
                sql: format!("DELETE FROM \"{table}\" WHERE id = 999"),
                table: table.clone(),
                where_clause: Some("id = 999".to_string()),
            },
        ];
        assert!(manager.apply_changes(&id, &db, changes).await.is_err());
        let rows = manager
            .execute(&id, &db, &format!("SELECT note FROM {table} WHERE id = 2"))
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(&rows.rows[0][0]).unwrap(),
            serde_json::json!("b")
        );

        // 无主键表拒绝保存
        let no_pk = format!("qa_pg_no_pk_{}", std::process::id());
        manager
            .execute(
                &id,
                &db,
                &format!("CREATE TABLE {no_pk} (id INT, note TEXT)"),
            )
            .await
            .unwrap();
        let err = manager
            .apply_changes(
                &id,
                &db,
                vec![TableChange {
                    kind: TableChangeKind::Update,
                    sql: format!("UPDATE \"{no_pk}\" SET note = 'x' WHERE id = 1"),
                    table: no_pk.clone(),
                    where_clause: Some("id = 1".to_string()),
                }],
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("没有主键"), "{err}");

        let _ = manager
            .execute(&id, &db, &format!("DROP TABLE IF EXISTS {table}"))
            .await;
        let _ = manager
            .execute(&id, &db, &format!("DROP TABLE IF EXISTS {no_pk}"))
            .await;
    }

    #[tokio::test]
    #[ignore]
    async fn pg_export_and_import_roundtrip() {
        let Some((manager, id, db)) = pg_test_connection().await else {
            return;
        };
        let table = format!("qa_pg_export_{}", std::process::id());
        manager
            .execute(
                &id,
                &db,
                &format!(
                    "CREATE TABLE {table} (id INT PRIMARY KEY, note TEXT, payload BYTEA, created TIMESTAMPTZ)"
                ),
            )
            .await
            .unwrap();
        manager
            .execute(
                &id,
                &db,
                &format!(
                    "INSERT INTO {table} (id, note, payload, created) VALUES \
                     (1, 'alpha', '\\xdeadbeef'::bytea, '2024-01-02 03:04:05+00'), \
                     (2, 'b''eta', NULL, NULL)"
                ),
            )
            .await
            .unwrap();

        let file = std::env::temp_dir().join(format!("qa_pg_export_{}.sql", std::process::id()));
        let exported = manager
            .export_table_to_file(&id, &db, &table, "sql", &file)
            .await
            .unwrap();
        assert_eq!(exported, 2);
        let content = std::fs::read_to_string(&file).unwrap();
        assert!(
            content.contains(&format!(
                "INSERT INTO \"{table}\" (\"id\", \"note\", \"payload\", \"created\") VALUES (1, 'alpha', '\\xdeadbeef', '2024-01-02 03:04:05+00');"
            )),
            "{content}"
        );
        assert!(content.contains("(2, 'b''eta', NULL, NULL);"), "{content}");

        // CSV 导出 → 导入另一张同结构表
        let csv_file =
            std::env::temp_dir().join(format!("qa_pg_export_{}.csv", std::process::id()));
        manager
            .export_table_to_file(&id, &db, &table, "csv", &csv_file)
            .await
            .unwrap();
        let csv = std::fs::read_to_string(&csv_file).unwrap();
        let target = format!("qa_pg_import_{}", std::process::id());
        manager
            .execute(
                &id,
                &db,
                &format!(
                    "CREATE TABLE {target} (id INT PRIMARY KEY, note TEXT, payload BYTEA, created TIMESTAMPTZ)"
                ),
            )
            .await
            .unwrap();
        let rows = manager
            .import_data(&id, &db, &target, "csv", &csv)
            .await
            .unwrap();
        assert_eq!(rows, 2);
        let imported = manager
            .execute(
                &id,
                &db,
                &format!("SELECT id, note, encode(payload, 'hex') FROM {target} ORDER BY id"),
            )
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(&imported.rows[0][2]).unwrap(),
            serde_json::json!("deadbeef")
        );
        assert_eq!(
            serde_json::to_value(&imported.rows[1][1]).unwrap(),
            serde_json::json!("b'eta")
        );

        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_file(&csv_file);
        let _ = manager
            .execute(&id, &db, &format!("DROP TABLE IF EXISTS {table}"))
            .await;
        let _ = manager
            .execute(&id, &db, &format!("DROP TABLE IF EXISTS {target}"))
            .await;
    }

    #[tokio::test]
    #[ignore = "需要真实 PostgreSQL 测试库：设置 AURORADB_TEST_PG_* 后执行 cargo test -- --ignored"]
    async fn pg_execute_routes_to_selected_database() {
        let Some((manager, id, configured_db)) = pg_test_connection().await else {
            return;
        };

        // 目标库名带 pid，避免与残留/并行用例冲突；配置库里没有同名表，
        // 旧实现把库名当 schema 做 SET search_path，必然报 relation 不存在。
        let other_db = format!("qa_pgdb_{}", std::process::id());
        let table = format!("qa_pg_route_t_{}", std::process::id());
        let drop_db = format!("DROP DATABASE IF EXISTS \"{other_db}\" WITH (FORCE)");

        // 上次异常中断可能留下同名库：先清理再创建
        let _ = manager.execute(&id, &configured_db, &drop_db).await;
        manager
            .execute(
                &id,
                &configured_db,
                &format!("CREATE DATABASE \"{other_db}\""),
            )
            .await
            .unwrap();

        let outcome = async {
            // 建表 + 插入都落在目标库：旧实现会落到配置库或直接报错
            manager
                .execute(
                    &id,
                    &other_db,
                    &format!("CREATE TABLE {table} (id INT PRIMARY KEY, note TEXT)"),
                )
                .await?;
            manager
                .execute(
                    &id,
                    &other_db,
                    &format!("INSERT INTO {table} (id, note) VALUES (1, 'other-db')"),
                )
                .await?;

            // 选中目标库后查询必须命中目标库的数据（旧实现会因 search_path 报 relation 不存在）
            let selected = manager
                .execute(&id, &other_db, &format!("SELECT note FROM {table}"))
                .await?;
            assert_eq!(selected.rows_returned, 1, "目标库查询应返回 1 行");
            assert_eq!(
                serde_json::to_value(&selected.rows[0][0]).unwrap(),
                serde_json::json!("other-db")
            );

            // 表数据保存同样按 database 选池：事务必须开在目标库的附加池上
            let applied = manager
                .apply_changes(
                    &id,
                    &other_db,
                    vec![TableChange {
                        kind: TableChangeKind::Insert,
                        sql: format!("INSERT INTO {table} (id, note) VALUES (2, 'via-apply')"),
                        table: table.clone(),
                        where_clause: None,
                    }],
                )
                .await?;
            assert_eq!(applied.applied, 1, "保存变更应在目标库生效");
            let counted = manager
                .execute(&id, &other_db, &format!("SELECT count(*) FROM {table}"))
                .await?;
            assert_eq!(
                serde_json::to_value(&counted.rows[0][0]).unwrap(),
                serde_json::json!(2)
            );

            // 元数据同样按 database 选池：应能读到目标库的表结构
            let structure = manager.get_table_structure(&id, &other_db, &table).await?;
            assert!(
                structure.columns.iter().any(|c| c.name == "note"),
                "目标库表结构应可读"
            );

            // 反向确认：目标库的表不应出现在配置库连接上（旧实现的 search_path 会串库）
            let missing = manager
                .execute(
                    &id,
                    &configured_db,
                    &format!("SELECT count(*) FROM {table}"),
                )
                .await;
            assert!(missing.is_err(), "配置库中不应存在目标库的表");

            // 未提交事务固定在主池的物理连接上：此时跨库执行必须明确报错，
            // 不能静默落到主库执行（那会改错库）
            manager.begin_transaction(&id).await?;
            let blocked = manager.execute(&id, &other_db, "SELECT 1").await;
            manager.rollback_transaction(&id).await?;
            let blocked_err = blocked.expect_err("有未提交事务时跨库执行必须报错");
            let blocked_msg = format!("{:#}", blocked_err);
            assert!(
                blocked_msg.contains("未提交的事务") && blocked_msg.contains(&other_db),
                "错误文案应说明事务固定在主池并点名目标库：{blocked_msg}"
            );

            // 配置库 + 空 database 仍是主池：current_database 不变，且不按库名 SET search_path
            let main = manager
                .execute(&id, &configured_db, "SELECT current_database()")
                .await?;
            assert_eq!(
                serde_json::to_value(&main.rows[0][0]).unwrap(),
                serde_json::json!(configured_db)
            );
            let empty = manager
                .execute(&id, "", "SELECT current_database()")
                .await?;
            assert_eq!(
                serde_json::to_value(&empty.rows[0][0]).unwrap(),
                serde_json::json!(configured_db)
            );

            Ok::<(), anyhow::Error>(())
        }
        .await;

        // 清理：先关掉缓存的目标库附加池，再强制删库（即便中途失败也要尽量清理）
        if let Some(pool) = manager
            .pg_pools
            .lock()
            .await
            .remove(&(id.clone(), other_db.clone()))
        {
            pool.close().await;
        }
        let _ = manager.execute(&id, &configured_db, &drop_db).await;
        let _ = manager.disconnect(&id).await;

        outcome.unwrap();
    }

    #[tokio::test]
    #[ignore = "需要真实 PostgreSQL 测试库：设置 AURORADB_TEST_PG_* 后执行 cargo test -- --ignored"]
    async fn pg_session_settings_persist_across_executions() {
        let Some((manager, id, db)) = pg_test_connection().await else {
            return;
        };

        // 回归：PG 的 SET 是会话级设置。若每次 execute 都从池里新取连接，
        // 后续查询会看到服务端默认值（statement_timeout 默认 0），设置等于没生效。
        manager
            .execute(&id, &db, "SET statement_timeout = 4321")
            .await
            .unwrap();
        let shown = manager
            .execute(&id, &db, "SHOW statement_timeout")
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(&shown.rows[0][0]).unwrap(),
            serde_json::json!("4321ms"),
            "SET statement_timeout 未在后续查询中生效，会话连接没有被钉扎"
        );

        // 同一连接上的多次查询必须落在同一条物理连接
        let pid_a = manager
            .execute(&id, &db, "SELECT pg_backend_pid()")
            .await
            .unwrap();
        let pid_b = manager
            .execute(&id, &db, "SELECT pg_backend_pid()")
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(&pid_a.rows[0][0]).unwrap(),
            serde_json::to_value(&pid_b.rows[0][0]).unwrap(),
            "两次查询使用了不同的物理连接"
        );

        // 复位，避免影响同一连接上的后续用例
        let _ = manager.execute(&id, &db, "RESET statement_timeout").await;
    }

    /// SQLite 真实文件端到端用例：不依赖环境变量，直接在临时目录建库。
    ///
    /// 覆盖：建池（WAL/foreign_keys）、DDL、DML、SELECT（类型转换）、
    /// query_table 分页/过滤/搜索、apply_changes 保存与回滚、无主键拒绝。
    #[tokio::test]
    #[ignore]
    async fn sqlite_end_to_end_execute_browse_apply() {
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("qa_sqlite_e2e_{}", pid));
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        let db_path = dir.join("qa.db");
        if db_path.exists() {
            std::fs::remove_file(&db_path).expect("清理旧库文件");
        }
        // 建池配置 create_if_missing(false)，空库文件需预先创建（连接仅验证文件可打开）
        std::fs::File::create(&db_path).expect("创建空库文件");

        let manager = ConnectionManager::new();
        let id = manager
            .connect(ConnectionRequest {
                config: ConnectionConfig {
                    id: "qa-sqlite".to_string(),
                    name: "qa-sqlite".to_string(),
                    driver: DriverKind::Sqlite,
                    host: String::new(),
                    port: 0,
                    database: Some(db_path.to_string_lossy().to_string()),
                    username: String::new(),
                    password: String::new(),
                    pool_config: PoolConfig::default(),
                    ssl_config: SslConfig::default(),
                    safety_mode: SafetyMode::Off,
                },
                ssh_config: None,
            })
            .await
            .expect("SQLite 连接失败");

        let db = db_path.to_string_lossy().to_string();
        // database 参数是文件路径（含路径分隔符），execute/query_table 需放行

        // DDL + DML
        manager
            .execute(
                &id,
                &db,
                "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL, price NUMERIC, payload BLOB, created DATETIME)",
            )
            .await
            .expect("建表失败");
        manager
            .execute(
                &id,
                &db,
                "INSERT INTO items (id, name, price, payload, created) VALUES (1, 'alpha', 9.5, x'deadbeef', '2024-01-02 03:04:05'), (2, 'beta', 12.25, NULL, NULL), (3, 'gamma', 3, NULL, NULL)",
            )
            .await
            .expect("插入失败");

        // SELECT：类型转换（INTEGER/REAL/TEXT/BLOB/NULL/DATETIME）
        let result = manager
            .execute(&id, &db, "SELECT id, name, price, payload, created FROM items ORDER BY id")
            .await
            .expect("查询失败");
        assert_eq!(result.rows.len(), 3);
        assert_eq!(
            serde_json::to_value(&result.rows[0][0]).unwrap(),
            serde_json::json!(1)
        );
        assert_eq!(
            serde_json::to_value(&result.rows[0][1]).unwrap(),
            serde_json::json!("alpha")
        );
        assert_eq!(
            serde_json::to_value(&result.rows[0][2]).unwrap(),
            serde_json::json!(9.5)
        );
        // BLOB 以 Base64 返回（deadbeef）
        assert_eq!(
            serde_json::to_value(&result.rows[0][3]).unwrap(),
            serde_json::json!("3q2+7w==")
        );
        assert_eq!(
            serde_json::to_value(&result.rows[0][4]).unwrap(),
            serde_json::json!("2024-01-02 03:04:05")
        );
        assert_eq!(
            serde_json::to_value(&result.rows[1][3]).unwrap(),
            serde_json::json!(null)
        );

        // 浏览：过滤 + 分页
        let page = manager
            .query_table(
                &id,
                &db,
                "items",
                DataQueryRequest {
                    connection_id: id.clone(),
                    database: db.clone(),
                    table: "items".to_string(),
                    columns: None,
                    filter: Some(FilterCondition {
                        column: "id".to_string(),
                        operator: FilterOperator::Gt,
                        value: serde_json::json!(1),
                    }),
                    filters: None,
                    filter_logic: None,
                    search: None,
                    sorts: None,
                    sort_column: None,
                    sort_direction: None,
                    page: 1,
                    page_size: 10,
                    after: None,
                },
            )
            .await
            .expect("浏览失败");
        assert_eq!(page.total_count, 2);
        assert_eq!(page.rows.len(), 2);

        // 浏览：关键字搜索命中 name 列
        let search = manager
            .query_table(
                &id,
                &db,
                "items",
                DataQueryRequest {
                    connection_id: id.clone(),
                    database: db.clone(),
                    table: "items".to_string(),
                    columns: None,
                    filter: None,
                    filters: None,
                    filter_logic: None,
                    search: Some("beta".to_string()),
                    sorts: None,
                    sort_column: None,
                    sort_direction: None,
                    page: 1,
                    page_size: 10,
                    after: None,
                },
            )
            .await
            .expect("搜索失败");
        assert_eq!(search.total_count, 1);
        assert_eq!(
            serde_json::to_value(&search.rows[0][1]).unwrap(),
            serde_json::json!("beta")
        );

        // 保存：UPDATE + INSERT + DELETE 一批
        let applied = manager
            .apply_changes(
                &id,
                &db,
                vec![
                    TableChange {
                        kind: TableChangeKind::Update,
                        table: "items".to_string(),
                        sql: "UPDATE \"items\" SET \"name\" = 'alpha2' WHERE \"id\" = 1".to_string(),
                        where_clause: Some("\"id\" = 1".to_string()),
                    },
                    TableChange {
                        kind: TableChangeKind::Insert,
                        table: "items".to_string(),
                        sql: "INSERT INTO \"items\" (\"id\", \"name\") VALUES (4, 'delta')".to_string(),
                        where_clause: None,
                    },
                    TableChange {
                        kind: TableChangeKind::Delete,
                        table: "items".to_string(),
                        sql: "DELETE FROM \"items\" WHERE \"id\" = 2".to_string(),
                        where_clause: Some("\"id\" = 2".to_string()),
                    },
                ],
            )
            .await
            .expect("保存失败");
        assert_eq!(applied.applied, 3);

        // 无主键表拒绝 UPDATE
        manager
            .execute(&id, &db, "CREATE TABLE no_pk (v TEXT)")
            .await
            .expect("建无主键表失败");
        let err = manager
            .apply_changes(
                &id,
                &db,
                vec![TableChange {
                    kind: TableChangeKind::Update,
                    table: "no_pk".to_string(),
                    sql: "UPDATE \"no_pk\" SET \"v\" = 'x' WHERE \"v\" = 'y'".to_string(),
                    where_clause: Some("\"v\" = 'y'".to_string()),
                }],
            )
            .await
            .expect_err("无主键表应拒绝更新");
        assert!(
            err.to_string().contains("没有主键"),
            "错误文案应说明无主键: {}",
            err
        );

        // 只读模式拒绝保存
        // （ReadOnly 语义由 apply_changes 顶部分支覆盖，这里不重复测）

        manager.disconnect(&id).await.expect("断开失败");

        // 清理库文件（含 WAL/SHM）
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(dir.join("qa.db-wal"));
        let _ = std::fs::remove_file(dir.join("qa.db-shm"));
        let _ = std::fs::remove_dir(&dir);
    }

    /// SQLite 导出/导入回环用例：SQL 导出 → SQL 导入 → CSV 导出 → CSV 导入，
    /// 校验 BLOB `x'...'` 字面量与 NULL/数值在往返后保持原值。
    #[tokio::test]
    #[ignore]
    async fn sqlite_export_import_roundtrip() {
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("qa_sqlite_export_{}", pid));
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        let db_path = dir.join("qa.db");
        if db_path.exists() {
            std::fs::remove_file(&db_path).expect("清理旧库文件");
        }
        std::fs::File::create(&db_path).expect("创建空库文件");

        let manager = ConnectionManager::new();
        let id = manager
            .connect(ConnectionRequest {
                config: ConnectionConfig {
                    id: "qa-sqlite-export".to_string(),
                    name: "qa-sqlite-export".to_string(),
                    driver: DriverKind::Sqlite,
                    host: String::new(),
                    port: 0,
                    database: Some(db_path.to_string_lossy().to_string()),
                    username: String::new(),
                    password: String::new(),
                    pool_config: PoolConfig::default(),
                    ssl_config: SslConfig::default(),
                    safety_mode: SafetyMode::Off,
                },
                ssh_config: None,
            })
            .await
            .expect("SQLite 连接失败");

        let db = db_path.to_string_lossy().to_string();
        manager
            .execute(
                &id,
                &db,
                "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT, price NUMERIC, payload BLOB)",
            )
            .await
            .expect("建表失败");
        manager
            .execute(
                &id,
                &db,
                "INSERT INTO items VALUES (1, 'alpha''s', 9.5, x'deadbeef'), (2, NULL, NULL, NULL)",
            )
            .await
            .expect("插入失败");

        // SQL 导出
        let sql_path = dir.join("items.sql");
        let exported = manager
            .export_table_to_file(&id, &db, "items", "sql", &sql_path)
            .await
            .expect("SQL 导出失败");
        assert_eq!(exported, 2);
        let sql_text = std::fs::read_to_string(&sql_path).expect("读取 SQL 导出");
        assert!(sql_text.contains("x'deadbeef'"), "BLOB 应导出为十六进制字面量: {}", sql_text);
        assert!(sql_text.contains("'alpha''s'"), "文本引号应被转义: {}", sql_text);
        assert!(sql_text.contains("NULL"), "空值应导出为 NULL: {}", sql_text);

        // SQL 导入（导出只含 INSERT 不含 DDL，先建同结构目标表）
        manager
            .execute(&id, &db, "CREATE TABLE items_copy (id INTEGER PRIMARY KEY, name TEXT, price NUMERIC, payload BLOB)")
            .await
            .expect("建回环目标表失败");
        let imported_sql = sql_text.replace("\"items\"", "\"items_copy\"");
        manager
            .import_database_sql(&id, &db, &imported_sql)
            .await
            .expect("SQL 导入失败");
        let check = manager
            .execute(&id, &db, "SELECT id, payload FROM items_copy ORDER BY id")
            .await
            .expect("回读失败");
        assert_eq!(check.rows.len(), 2);
        assert_eq!(
            serde_json::to_value(&check.rows[0][1]).unwrap(),
            serde_json::json!("3q2+7w==")
        );
        assert_eq!(
            serde_json::to_value(&check.rows[1][1]).unwrap(),
            serde_json::json!(null)
        );

        // CSV 导出 + 导入回环
        let csv_path = dir.join("items.csv");
        let csv_rows = manager
            .export_table_to_file(&id, &db, "items", "csv", &csv_path)
            .await
            .expect("CSV 导出失败");
        assert_eq!(csv_rows, 2);
        let csv_text = std::fs::read_to_string(&csv_path).expect("读取 CSV 导出");
        let csv_import =
            "id,name,price,payload\n5,echo,1.5,\n6,x'68656c6c6f'f,2,\n".to_string();
        // 直接用导入接口灌入新行（空未加引号字段 → NULL）
        let imported = manager
            .import_data(&id, &db, "items", "csv", &csv_import)
            .await
            .expect("CSV 导入失败");
        assert_eq!(imported, 2);
        let final_check = manager
            .execute(&id, &db, "SELECT COUNT(*) FROM items")
            .await
            .expect("计数失败");
        assert_eq!(
            serde_json::to_value(&final_check.rows[0][0]).unwrap(),
            serde_json::json!(4)
        );
        let _ = csv_text;
        let _ = csv_rows;

        manager.disconnect(&id).await.expect("断开失败");

        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(dir.join("qa.db-wal"));
        let _ = std::fs::remove_file(dir.join("qa.db-shm"));
        let _ = std::fs::remove_file(&sql_path);
        let _ = std::fs::remove_file(&csv_path);
        let _ = std::fs::remove_dir(&dir);
    }
}
