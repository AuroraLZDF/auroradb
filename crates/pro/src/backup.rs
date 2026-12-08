//! 数据库完整备份与还原（专业版）。
//!
//! 复用核心 crate 的外部客户端调用能力（MySQL: `mysqldump` / `mysql`，
//! PostgreSQL: `pg_dump` / `psql`），这里只负责从连接管理器取连接快照并按驱动分派。

use anyhow::{anyhow, Result};
use auroradb_core::connection::driver::DriverKind;
use auroradb_core::connection::transfer::{
    run_mysql_script_file, run_mysqldump_to_file, run_pg_dump_to_file, run_pg_script_file,
    validate_script_file_safety_mode, ImportProgress, ImportReporter,
};
use auroradb_core::connection::ConnectionManager;
use std::path::{Path, PathBuf};

/// 触发完整备份：根据驱动调用 mysqldump / pg_dump，写入用户选择的路径。
pub async fn backup_database(
    manager: &ConnectionManager,
    connection_id: &str,
    database: &str,
    output_path: &str,
) -> Result<u64> {
    let snapshot = manager.connection_snapshot(connection_id).await?;

    // SSH 隧道存在时走本地转发端口
    let (host, port) = match snapshot.tunnel_local_port {
        Some(local_port) => ("127.0.0.1".to_string(), local_port),
        None => (snapshot.config.host.clone(), snapshot.config.port),
    };

    // 确保输出目录存在（用户可能在对话框中输入了尚不存在的目录）
    let output_path = PathBuf::from(output_path);
    if let Some(parent) = output_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).ok();
        }
    }

    if snapshot.config.driver == DriverKind::Postgres {
        return run_pg_dump_to_file(
            &host,
            port,
            database,
            &snapshot.config.username,
            &snapshot.config.password,
            &snapshot.ssl_config,
            snapshot.tls_disabled,
            &output_path,
        )
        .await;
    }

    // SQLite 单文件库：备份即复制库文件（含未落盘的 WAL），无需外部工具
    if snapshot.config.driver == DriverKind::Sqlite {
        return run_sqlite_backup_to_file(connection_id, database, &output_path).await;
    }

    run_mysqldump_to_file(
        &host,
        port,
        database,
        &snapshot.config.username,
        &snapshot.config.password,
        &snapshot.ssl_config,
        &output_path,
    )
    .await
}

/// 从 dump 文件还原数据库（MySQL 用 stdin 管道把脚本喂给 `mysql`，PostgreSQL 喂给 `psql`）
///
/// 传入 `reporter` 时推送字节进度与语句流水，前端据此展示还原进度。
pub async fn restore_database(
    manager: &ConnectionManager,
    connection_id: &str,
    database: &str,
    dump_path: &str,
    reporter: Option<ImportReporter>,
) -> Result<()> {
    let snapshot = manager.connection_snapshot(connection_id).await?;

    // SSH 隧道存在时走本地转发端口
    let (host, port) = match snapshot.tunnel_local_port {
        Some(local_port) => ("127.0.0.1".to_string(), local_port),
        None => (snapshot.config.host.clone(), snapshot.config.port),
    };

    let path = PathBuf::from(dump_path);
    if !path.is_file() {
        return Err(anyhow!("备份文件不存在：{}", dump_path));
    }

    // MySQL / PostgreSQL 通过外部客户端执行脚本，不走 manager.execute 的访问模式
    // 守卫，必须先逐条校验（安全模式为 Off 时不读文件，行为不变）；
    // SQLite 还原是整文件替换、不执行 SQL，无需守卫。
    if snapshot.config.driver != DriverKind::Sqlite {
        validate_script_file_safety_mode(
            snapshot.config.safety_mode,
            snapshot.config.driver,
            &path,
        )
        .await?;
    }

    if snapshot.config.driver == DriverKind::Postgres {
        run_pg_script_file(
            &host,
            port,
            database,
            &snapshot.config.username,
            &snapshot.config.password,
            &snapshot.ssl_config,
            snapshot.tls_disabled,
            &path,
            "还原",
            reporter,
        )
        .await?;
    } else if snapshot.config.driver == DriverKind::Sqlite {
        run_sqlite_restore_from_file(manager, connection_id, &path, reporter).await?;
    } else {
        run_mysql_script_file(
            &host,
            port,
            database,
            &snapshot.config.username,
            &snapshot.config.password,
            &snapshot.ssl_config,
            &path,
            "还原",
            reporter,
        )
        .await?;
    }
    // 还原脚本可能重建表结构，清空缓存让刷新能拿到最新列表
    manager.invalidate_metadata_cache(connection_id).await;
    Ok(())
}

/// SQLite 备份：复制当前库文件到用户选择的路径。
///
/// 注意：这是文件复制而非在线 `VACUUM INTO`；还原路径会通过 SQLite 连接
/// 重新整理并校验备份，不能把这里的复制等同于 WAL 一致性快照。
async fn run_sqlite_backup_to_file(
    connection_id: &str,
    database: &str,
    output_path: &Path,
) -> Result<u64> {
    // database 参数即库文件路径（SQLite 连接的 database 就是文件）
    let source = Path::new(database);
    if !source.is_file() {
        return Err(anyhow!("SQLite 数据库文件不存在：{}", database));
    }

    let output = output_path.to_path_buf();
    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).ok();
        }
    }

    // 输出文件必须事先不存在（VACUUM INTO 语义要求）
    let _ = std::fs::remove_file(&output);

    match std::fs::copy(source, &output) {
        Ok(bytes) => Ok(bytes),
        Err(e) => Err(anyhow!("复制 SQLite 数据库文件失败：{}", e)),
    }
    .inspect(|bytes| {
        tracing::info!(
            "SQLite 备份完成（连接 {}）：{} -> {}（{} 字节）",
            connection_id,
            database,
            output.display(),
            bytes
        );
    })
}

/// SQLite 还原：校验备份库后，由 core 关闭连接、替换文件并重新建连。
async fn run_sqlite_restore_from_file(
    manager: &ConnectionManager,
    connection_id: &str,
    dump_path: &Path,
    reporter: Option<ImportReporter>,
) -> Result<()> {
    let source_size = std::fs::metadata(dump_path)?.len();
    if let Some(reporter) = reporter.as_deref() {
        reporter(ImportProgress {
            bytes: 0,
            total: source_size,
            lines: Vec::new(),
            done: false,
            success: false,
        });
    }

    match manager
        .replace_sqlite_database(connection_id, dump_path)
        .await
    {
        Ok(()) => {
            if let Some(reporter) = reporter.as_deref() {
                reporter(ImportProgress {
                    bytes: source_size,
                    total: source_size,
                    lines: Vec::new(),
                    done: true,
                    success: true,
                });
            }
            tracing::info!(
                "SQLite 还原完成（连接 {}）：{} 字节",
                connection_id,
                source_size
            );
            Ok(())
        }
        Err(error) => {
            if let Some(reporter) = reporter.as_deref() {
                reporter(ImportProgress {
                    bytes: 0,
                    total: source_size,
                    lines: Vec::new(),
                    done: true,
                    success: false,
                });
            }
            Err(error.context("SQLite 数据库还原失败"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use auroradb_core::connection::types::{
        ConnectionConfig, ConnectionRequest, PoolConfig, SafetyMode, SslConfig,
    };
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{SystemTime, UNIX_EPOCH};

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    fn test_dir(label: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "auroradb-sqlite-restore-{label}-{}-{nonce}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    async fn create_database(path: &Path, table: &str, marker: &str) {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        sqlx::query(&format!("CREATE TABLE {table} (value TEXT NOT NULL)"))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(&format!("INSERT INTO {table} (value) VALUES (?)"))
            .bind(marker)
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
    }

    fn sqlite_request(id: &str, path: &Path) -> ConnectionRequest {
        ConnectionRequest {
            config: ConnectionConfig {
                id: id.to_string(),
                name: id.to_string(),
                driver: DriverKind::Sqlite,
                host: String::new(),
                port: 0,
                database: Some(path.to_string_lossy().into_owned()),
                username: String::new(),
                password: String::new(),
                pool_config: PoolConfig::default(),
                ssl_config: SslConfig::default(),
                safety_mode: SafetyMode::Off,
            },
            ssh_config: None,
        }
    }

    fn event_sink() -> (ImportReporter, Arc<Mutex<Vec<ImportProgress>>>) {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        let reporter = Arc::new(move |progress: ImportProgress| {
            sink.lock().unwrap().push(progress);
        });
        (reporter, events)
    }

    #[tokio::test]
    async fn sqlite_restore_replaces_data_and_reconnects() {
        let dir = test_dir("success");
        let target = dir.join("current.db");
        let source = dir.join("backup.db");
        create_database(&target, "old_rows", "old-value").await;
        create_database(&source, "backup_rows", "from-backup").await;

        let manager = ConnectionManager::new();
        let connection_id = "sqlite-restore-success";
        manager
            .connect(sqlite_request(connection_id, &target))
            .await
            .unwrap();
        let (reporter, events) = event_sink();

        restore_database(
            &manager,
            connection_id,
            &target.to_string_lossy(),
            &source.to_string_lossy(),
            Some(reporter),
        )
        .await
        .unwrap();

        // 通过还原后重新建立的 manager 连接查询，既验证文件内容，也验证重连成功。
        let snapshot = manager.connection_snapshot(connection_id).await.unwrap();
        let pool = snapshot.pool.as_sqlite("test").unwrap();
        let value = sqlx::query_scalar::<_, String>("SELECT value FROM backup_rows")
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(value, "from-backup");
        let old_table_count = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'old_rows'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(old_table_count, 0, "旧库表不应残留");

        let (done, success, bytes, total) = {
            let events = events.lock().unwrap();
            let last = events.last().expect("应上报结束事件");
            (last.done, last.success, last.bytes, last.total)
        };
        assert!(done);
        assert!(success);
        assert_eq!(bytes, total);

        manager.disconnect(connection_id).await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sqlite_restore_rejects_invalid_file_without_touching_original() {
        let dir = test_dir("invalid");
        let target = dir.join("current.db");
        let invalid = dir.join("invalid.db");
        create_database(&target, "old_rows", "still-original").await;
        std::fs::write(&invalid, b"this is definitely not a sqlite database").unwrap();

        let manager = ConnectionManager::new();
        let connection_id = "sqlite-restore-invalid";
        manager
            .connect(sqlite_request(connection_id, &target))
            .await
            .unwrap();
        let (reporter, events) = event_sink();

        let error = restore_database(
            &manager,
            connection_id,
            &target.to_string_lossy(),
            &invalid.to_string_lossy(),
            Some(reporter),
        )
        .await
        .expect_err("非法文件必须拒绝");
        assert!(error.to_string().contains("SQLite"), "{error:#}");

        let snapshot = manager.connection_snapshot(connection_id).await.unwrap();
        let pool = snapshot.pool.as_sqlite("test").unwrap();
        let value = sqlx::query_scalar::<_, String>("SELECT value FROM old_rows")
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(value, "still-original", "非法备份不得改变原库");

        let (reported_success, done, success) = {
            let events = events.lock().unwrap();
            let reported_success = events.iter().any(|event| event.done && event.success);
            let last = events.last().expect("应上报结束事件");
            (reported_success, last.done, last.success)
        };
        assert!(!reported_success, "失败时不得上报成功事件");
        assert!(done);
        assert!(!success);

        manager.disconnect(connection_id).await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
