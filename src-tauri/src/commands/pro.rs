//! 专业版命令：结构对比、实例监控、备份还原、ER 图、全局搜索、执行计划。

use super::connection::{
    execute_with_audit, fail, ConnectionManagerState, ImportProgressPayload,
};
use auroradb_core::audit::AuditLog;
use auroradb_core::connection::driver::DriverKind;
use auroradb_core::connection::transfer::{ImportProgress, ImportReporter};
use auroradb_core::sql::{classify_sql, SqlKind};
use auroradb_pro::er_diagram::{get_er_diagram_data as fetch_er_diagram, ErDiagramData};
use auroradb_pro::explain::{explain as explain_sql_plan, ExplainPlan};
use auroradb_pro::global_search::{
    global_search as run_global_search, GlobalSearchRequest, GlobalSearchResult,
};
use auroradb_pro::monitor::{
    get_process_list as fetch_process_list, get_server_metrics as fetch_server_metrics,
    kill_process as kill_server_process, ProcessInfo, ServerMetrics,
};
use auroradb_pro::data_diff::{CommonTableInfo, DataApplyGroup, DataDiff, ApplyDataDiffResult};
use auroradb_pro::schema_diff::{
    compare_schemas as diff_schemas, ApplySchemaDiffResult, SchemaDiff,
};
use std::sync::Arc;
use tauri::{command, Emitter, State};
use tauri_plugin_dialog::{DialogExt, FilePath};

/// 对比两个库的表结构，返回差异与迁移脚本
#[command]
pub async fn compare_schemas(
    state: State<'_, ConnectionManagerState>,
    source_connection_id: String,
    source_database: String,
    target_connection_id: String,
    target_database: String,
) -> Result<SchemaDiff, String> {
    let manager = state.manager.read().await;

    diff_schemas(
        &manager,
        &source_connection_id,
        &source_database,
        &target_connection_id,
        &target_database,
    )
    .await
    .map_err(|e| fail(&e))
}

/// 将 Schema 差异迁移脚本应用到目标库，返回应用结果与失败序号。
///
/// 按目标方言的事务能力分两种策略：
/// - 可事务化（MySQL 纯 DML、PostgreSQL、SQLite）：全部语句包进单个事务，
///   任一语句失败即回滚，返回 applied=0——所有语句要么全部生效要么全部不生效。
///   PostgreSQL / SQLite 的 DDL 本身就是事务性的（可随事务回滚），与 MySQL DDL
///   的服务器隐式提交是方言差异，因此这两种方言无需区分迁移内容是否含 DDL；
/// - 不可事务化（MySQL 含 DDL，DDL 已随自动提交生效；PG 目标库为非主池库——
///   事务固定钉扎在主池，附加池无法共享事务）：逐条执行、失败即停，
///   返回失败序号（failed_at），MySQL 场景错误信息告知已生效条数与后续处理方式。
#[command]
pub async fn apply_schema_diff(
    state: State<'_, ConnectionManagerState>,
    audit: State<'_, AuditLog>,
    connection_id: String,
    database: String,
    statements: Vec<String>,
) -> Result<ApplySchemaDiffResult, String> {
    let manager = state.manager.read().await;
    let config = manager
        .connection_snapshot(&connection_id)
        .await
        .map_err(|e| fail(&e))?
        .config;
    let driver = config.driver;

    let is_mysql = driver == DriverKind::MySql;
    // 仅 MySQL 需要按迁移内容区分：DDL 会隐式提交、无法用事务保证原子性；
    // PG / SQLite 的 DDL 可随事务回滚，全部走事务路径
    let contains_ddl = is_mysql
        && statements
            .iter()
            .any(|sql| classify_sql(sql) == SqlKind::Ddl);

    // 是否可用持久事务 API 包住整个迁移：
    // - MySQL：仅纯 DML（含 DDL 会隐式提交，无法回滚）；
    // - PostgreSQL：DDL 事务性，但事务固定钉扎在主池上，目标库为非主池库
    //   （执行器按库名另建附加池）时无法在事务中跨池执行，保持逐条执行；
    //   主池判定与执行器的 pg_needs_target_pool 规则一致；
    // - SQLite：单文件库只有主池，DDL 同样事务性，始终可事务化。
    let can_transact = match driver {
        DriverKind::MySql => !contains_ddl,
        DriverKind::Postgres => {
            let current_db = manager
                .get_status(&connection_id)
                .await
                .ok()
                .and_then(|status| status.database);
            pg_uses_main_pool(&database, config.database.as_deref(), current_db.as_deref())
        }
        // SQLite 池 max=1：事务期间连接被钉扎出池、所有语句固定在其上执行，
        // 不存在与池内其他连接的并发争用
        DriverKind::Sqlite => true,
    };

    // 可事务化迁移：持久事务包裹，任一语句失败即回滚全部。
    // 语句仍经 manager.execute 逐条下发——事务进行中时执行器会自动复用
    // begin_transaction 钉扎的事务连接（MySQL / PG / SQLite 执行路径均如此），
    // 不存在每条语句各自 acquire 而脱离事务的问题。
    if can_transact {
        manager
            .begin_transaction(&connection_id)
            .await
            .map_err(|e| fail(&e))?;
        for (idx, sql) in statements.iter().enumerate() {
            if let Err(e) =
                execute_with_audit(&state, &audit, &connection_id, &database, sql).await
            {
                // 回滚后所有语句都未生效；回滚本身失败也要如实告知
                let detail = match manager.rollback_transaction(&connection_id).await {
                    Ok(()) => format!("{}；事务已回滚，{} 条语句均未生效", e, idx),
                    Err(rollback_error) => format!("{}；事务回滚失败：{}", e, rollback_error),
                };
                return Ok(ApplySchemaDiffResult {
                    applied: 0,
                    failed_at: Some(idx + 1),
                    error: Some(detail),
                });
            }
        }
        if let Err(e) = manager.commit_transaction(&connection_id).await {
            // 提交失败时事务被丢弃（sqlx 落回滚），语句同样未生效
            return Ok(ApplySchemaDiffResult {
                applied: 0,
                failed_at: None,
                error: Some(format!("迁移语句已执行但提交事务失败（未生效）：{}", e)),
            });
        }
        return Ok(ApplySchemaDiffResult {
            applied: statements.len(),
            failed_at: None,
            error: None,
        });
    }

    // 不可事务化迁移：逐条执行，失败即停并报告已生效条数
    //（MySQL DDL 会被服务器自动提交，失败前的语句可能已生效，无法回滚；
    // PG 非主池库走附加池，无法与主池事务共享，保持原有部分生效语义）
    let mut applied = 0usize;
    for (idx, sql) in statements.iter().enumerate() {
        if let Err(e) = execute_with_audit(&state, &audit, &connection_id, &database, sql).await {
            let detail = if is_mysql {
                format!(
                    "{}；前 {} 条语句已生效（MySQL DDL 自动提交，无法回滚），请核对后手动处理剩余部分",
                    e, applied
                )
            } else {
                e
            };
            return Ok(ApplySchemaDiffResult {
                applied,
                failed_at: Some(idx + 1),
                error: Some(detail),
            });
        }
        applied += 1;
    }

    Ok(ApplySchemaDiffResult {
        applied,
        failed_at: None,
        error: None,
    })
}

/// PG 目标库是否沿用主池（与执行器的 `pg_needs_target_pool` 规则保持一致）。
///
/// PG 的 database 在连接时固定、无法在同一连接内切换；空库表示「未选择库」，
/// 与连接配置库或主池实际落地库相同都沿用主池，只有真正不同的库才需要附加池。
/// 事务固定钉扎在主池上，因此只有主池库的迁移才能整体包事务。
fn pg_uses_main_pool(database: &str, configured: Option<&str>, current: Option<&str>) -> bool {
    database.is_empty() || configured == Some(database) || current == Some(database)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pg_uses_main_pool_matches_executor_rule() {
        // 空库 = 未选择库（SQL 编辑器默认值），沿用主池与服务端默认 search_path
        assert!(pg_uses_main_pool("", Some("app"), Some("app")));
        // 与连接配置库相同
        assert!(pg_uses_main_pool("app", Some("app"), None));
        // 配置未填库时由服务端决定落地库，与主池实际库相同也沿用主池
        assert!(pg_uses_main_pool("alice", None, Some("alice")));
        // 真正不同的库需要附加池，无法与主池事务共享
        assert!(!pg_uses_main_pool("other", Some("app"), Some("app")));
        assert!(!pg_uses_main_pool("other", None, None));
    }
}

/// 对比两个库同名表的数据，返回差异与同步脚本
///
/// `tables` 为要对比的表名白名单（空表示全部共有表）；`includeDeletes`
/// 控制是否生成 DELETE 语句（目标库多余行默认不删，勾选后重新对比才生成）。
#[command]
pub async fn compare_table_data(
    state: State<'_, ConnectionManagerState>,
    source_connection_id: String,
    source_database: String,
    target_connection_id: String,
    target_database: String,
    tables: Option<Vec<String>>,
    include_deletes: bool,
) -> Result<DataDiff, String> {
    let manager = state.manager.read().await;

    auroradb_pro::data_diff::compare_table_data(
        &manager,
        &source_connection_id,
        &source_database,
        &target_connection_id,
        &target_database,
        tables,
        include_deletes,
    )
    .await
    .map_err(|e| fail(&e))
}

/// 列出两个库的共有表及元信息，供数据对比前勾选
#[command]
pub async fn list_common_tables(
    state: State<'_, ConnectionManagerState>,
    source_connection_id: String,
    source_database: String,
    target_connection_id: String,
    target_database: String,
) -> Result<Vec<CommonTableInfo>, String> {
    let manager = state.manager.read().await;

    auroradb_pro::data_diff::list_common_tables(
        &manager,
        &source_connection_id,
        &source_database,
        &target_connection_id,
        &target_database,
    )
    .await
    .map_err(|e| fail(&e))
}

/// 将数据差异脚本应用到目标库：按表分事务，失败回滚该表并定位报错
#[command]
pub async fn apply_data_diff(
    state: State<'_, ConnectionManagerState>,
    audit: State<'_, AuditLog>,
    connection_id: String,
    database: String,
    groups: Vec<DataApplyGroup>,
) -> Result<ApplyDataDiffResult, String> {
    let manager = state.manager.read().await;

    // 数据同步语句全部为 DML，始终可事务化：按表分事务，
    // 任一语句失败即回滚该表，已提交的表保持生效
    let mut applied = 0usize;
    for group in &groups {
        manager
            .begin_transaction(&connection_id)
            .await
            .map_err(|e| fail(&anyhow::anyhow!("为表 {} 开启事务失败: {}", group.table, e)))?;
        for (idx, sql) in group.statements.iter().enumerate() {
            if let Err(e) = execute_with_audit(&state, &audit, &connection_id, &database, sql).await
            {
                // 回滚该表全部语句；已提交的表保持生效
                let detail = match manager.rollback_transaction(&connection_id).await {
                    Ok(()) => format!("{}；表 {} 的事务已回滚，该表语句均未生效", e, group.table),
                    Err(rollback_error) => {
                        format!("{}；表 {} 的事务回滚失败：{}", e, group.table, rollback_error)
                    }
                };
                return Ok(ApplyDataDiffResult {
                    applied,
                    failed_table: Some(group.table.clone()),
                    failed_at: Some(idx + 1),
                    error: Some(detail),
                });
            }
        }
        if let Err(e) = manager.commit_transaction(&connection_id).await {
            return Ok(ApplyDataDiffResult {
                applied,
                failed_table: Some(group.table.clone()),
                failed_at: None,
                error: Some(format!(
                    "表 {} 的语句已执行但提交事务失败（未生效）：{}",
                    group.table, e
                )),
            });
        }
        applied += group.statements.len();
    }

    Ok(ApplyDataDiffResult {
        applied,
        failed_table: None,
        failed_at: None,
        error: None,
    })
}

/// 读取服务端会话/进程列表
#[command]
pub async fn get_process_list(
    state: State<'_, ConnectionManagerState>,
    connection_id: String,
) -> Result<Vec<ProcessInfo>, String> {
    let manager = state.manager.read().await;

    fetch_process_list(&manager, &connection_id)
        .await
        .map_err(|e| fail(&e))
}

/// 终止指定会话
#[command]
pub async fn kill_process(
    state: State<'_, ConnectionManagerState>,
    connection_id: String,
    process_id: u64,
) -> Result<(), String> {
    let manager = state.manager.read().await;

    kill_server_process(&manager, &connection_id, process_id)
        .await
        .map_err(|e| fail(&e))
}

/// 读取服务端运行指标（版本、连接数、QPS、慢查询、缓冲池命中率等）
#[command]
pub async fn get_server_metrics(
    state: State<'_, ConnectionManagerState>,
    connection_id: String,
) -> Result<ServerMetrics, String> {
    let manager = state.manager.read().await;

    fetch_server_metrics(&manager, &connection_id)
        .await
        .map_err(|e| fail(&e))
}

/// 解释 SQL 执行计划（EXPLAIN FORMAT=JSON / EXPLAIN (FORMAT JSON)）
///
/// 前端调用：`invoke('explain_sql', { connectionId, database, sql })`
#[command]
pub async fn explain_sql(
    state: State<'_, ConnectionManagerState>,
    connection_id: String,
    database: String,
    sql: String,
) -> Result<ExplainPlan, String> {
    let manager = state.manager.read().await;

    explain_sql_plan(&manager, &connection_id, &database, &sql)
        .await
        .map_err(|e| fail(&e))
}

/// 拉取整个数据库的 ER 图数据（所有表 + 所有外键）
///
/// 前端调用：`invoke('get_er_diagram_data', { connectionId, database })`
#[command]
pub async fn get_er_diagram_data(
    state: State<'_, ConnectionManagerState>,
    connection_id: String,
    database: String,
) -> Result<ErDiagramData, String> {
    let manager = state.manager.read().await;

    fetch_er_diagram(&manager, &connection_id, &database)
        .await
        .map_err(|e| fail(&e))
}

/// 触发完整数据库备份（mysqldump 子进程）
///
/// 由用户在系统保存对话框中选择输出路径，后端直接把 dump 写入该文件。
#[command]
pub async fn backup_database(
    window: tauri::Window,
    state: State<'_, ConnectionManagerState>,
    connection_id: String,
    database: String,
    default_filename: String,
) -> Result<String, String> {

    let (tx, rx) = tokio::sync::oneshot::channel::<Option<FilePath>>();
    window
        .dialog()
        .file()
        .set_title("备份数据库")
        .set_file_name(&default_filename)
        .add_filter("SQL 文件", &["sql"])
        .add_filter("所有文件", &["*"])
        .save_file(move |path| {
            let _ = tx.send(path);
        });

    let output_path = match rx.await {
        Ok(Some(path)) => path.to_string(),
        Ok(None) => return Err("用户取消了保存操作".to_string()),
        Err(_) => return Err("对话框操作被取消".to_string()),
    };

    let manager = state.manager.read().await;
    auroradb_pro::backup::backup_database(&manager, &connection_id, &database, &output_path)
        .await
        .map_err(|e| fail(&e))?;

    Ok(output_path)
}

/// 从 dump 文件还原数据库
///
/// 执行过程中推送 `restore-progress` 事件，前端据此展示字节进度与逐条语句流水，
/// 避免大文件还原期间界面只有静止的按钮、用户无从判断是否卡死。
#[command]
pub async fn restore_database(
    window: tauri::Window,
    state: State<'_, ConnectionManagerState>,
    connection_id: String,
    database: String,
    dump_path: String,
) -> Result<(), String> {
    let manager = state.manager.read().await;

    let reporter: ImportReporter = Arc::new(move |progress: ImportProgress| {
        let payload = ImportProgressPayload {
            task_id: String::new(),
            bytes: progress.bytes,
            total: progress.total,
            lines: progress.lines,
            done: progress.done,
            success: progress.success,
        };
        let _ = window.emit("restore-progress", payload);
    });

    auroradb_pro::backup::restore_database(
        &manager,
        &connection_id,
        &database,
        &dump_path,
        Some(reporter),
    )
    .await
    .map_err(|e| fail(&e))
}

/// 跨库全局搜索：按表名 / 字段名 / 数据内容查找
#[command]
pub async fn global_search(
    state: State<'_, ConnectionManagerState>,
    request: GlobalSearchRequest,
) -> Result<GlobalSearchResult, String> {
    let manager = state.manager.read().await;
    run_global_search(&manager, request)
        .await
        .map_err(|e| fail(&e))
}
