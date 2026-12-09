//! 表数据对比
//! 对比两个库同名表的数据差异，生成 INSERT / UPDATE / DELETE 同步脚本。
//! 方向约定与 Schema 对比一致：source 为基准（源库），target 为待同步（目标库）；
//! INSERT 表示源库有而目标库没有的行，UPDATE 表示主键相同但内容不同的行，
//! DELETE 表示目标库多余、源库已不存在的行（默认不生成，需调用方显式开启）。
//!
//! 对比策略：
//! - 预检：COUNT(*) + BIT_XOR(CRC32(...)) 全行指纹，一致的表直接跳过，零行级开销；
//! - 有主键（且两侧主键一致）：按主键 keyset 分页流式对比，内存占用与表大小无关；
//! - 无主键 / 主键不一致：全行指纹哈希对比，仅生成追加式 INSERT（无法定位旧行），
//!   行数超过上限时整表跳过，绝不输出不完整差异。
//!
//! 取值口径：所有列统一在服务端转为文本取回（二进制列 HEX、其余 CAST AS CHAR），
//! 生成脚本时再按列类型还原字面量，避免客户端类型解码差异与精度丢失。
//! 字符串比较与 MySQL 排序规则的差异仅影响极端大小写混合主键的配对，
//! 失败模式是安全的主键冲突（INSERT 报错、该表事务回滚），不会静默写错数据。

use anyhow::{anyhow, Result};
use auroradb_core::connection::driver::DriverKind;
use auroradb_core::connection::metadata::with_metadata_timeout;
use auroradb_core::connection::validation::{escape_string, validate_identifier};
use auroradb_core::connection::ConnectionManager;
use serde::Serialize;
use sqlx::{MySqlPool, Row};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet, VecDeque};

/// 主键 keyset 分页的每页行数
const KEYSET_CHUNK: i64 = 500;
/// 多行 INSERT 的行数上限（兼顾语句数与 max_allowed_packet）
const INSERT_BATCH_ROWS: usize = 50;
/// 多行 INSERT 的近似字节数上限（超过则提前切分，防止大字段撑爆语句）
const INSERT_BATCH_BYTES: usize = 1_000_000;
/// 无主键表允许对比的最大行数（单侧），超过即整表跳过
const NON_KEYED_ROW_CAP: usize = 100_000;
/// 无主键表分页拉取的每页行数
const NON_KEYED_CHUNK: i64 = 1000;

/// 参与对比的列（已排除生成列：无法 INSERT / UPDATE）
#[derive(Debug, Clone, PartialEq)]
struct DataColumn {
    name: String,
    data_type: String,
}

/// 数据对比汇总
#[derive(Debug, Clone, Default, Serialize)]
pub struct DataDiffSummary {
    pub compared_tables: usize,
    pub identical_tables: usize,
    pub inserted_rows: usize,
    pub updated_rows: usize,
    pub deleted_rows: usize,
}

/// 单表数据差异
#[derive(Debug, Clone, Serialize)]
pub struct DataTableDiff {
    pub name: String,
    /// 是否按主键精确对比（false 表示无主键 / 主键不一致，仅追加式 INSERT）
    pub keyed: bool,
    pub inserted_rows: usize,
    pub updated_rows: usize,
    pub deleted_rows: usize,
    pub insert_statements: Vec<String>,
    pub update_statements: Vec<String>,
    /// include_deletes=false 时为空（计数保留，语句不生成）
    pub delete_statements: Vec<String>,
    /// 整表跳过原因（结构不兼容、行数超限等）
    pub skipped_reason: Option<String>,
}

/// 数据对比结果：source 为基准，target 为待同步；只列出存在差异或被跳过的表
#[derive(Debug, Clone, Serialize)]
pub struct DataDiff {
    pub source_database: String,
    pub target_database: String,
    pub tables: Vec<DataTableDiff>,
    pub summary: DataDiffSummary,
}

/// 数据差异脚本执行结果：按表分事务应用，失败时定位到表与语句序号
#[derive(Debug, Clone, Serialize)]
pub struct ApplyDataDiffResult {
    /// 成功执行的语句总数（含失败表之前已提交的表）
    pub applied: usize,
    pub failed_table: Option<String>,
    /// 失败表内失败语句的序号（从 1 开始）
    pub failed_at: Option<usize>,
    pub error: Option<String>,
}

/// 一张表的待应用语句组（apply_data_diff 的请求载荷）
#[derive(Debug, Clone, serde::Deserialize)]
pub struct DataApplyGroup {
    pub table: String,
    pub statements: Vec<String>,
}

/// 对比两个连接上的库数据，返回差异与同步脚本
///
/// `tables` 为要对比的表名白名单（None 表示全部共有表）；全库对比数据量过大时，
/// 由前端先列出共有表让用户勾选，再只对比选中的表。
pub async fn compare_table_data(
    manager: &ConnectionManager,
    source_connection: &str,
    source_database: &str,
    target_connection: &str,
    target_database: &str,
    tables: Option<Vec<String>>,
    include_deletes: bool,
) -> Result<DataDiff> {
    let source_driver = manager.driver_of(source_connection).await?;
    let target_driver = manager.driver_of(target_connection).await?;

    match (source_driver, target_driver) {
        (DriverKind::MySql, DriverKind::MySql) => {
            compare_table_data_mysql(
                manager,
                source_connection,
                source_database,
                target_connection,
                target_database,
                tables,
                include_deletes,
            )
            .await
        }
        (source_driver, target_driver) => Err(anyhow!(
            "数据对比暂仅支持 MySQL：源为 {}，目标为 {}",
            source_driver.display_name(),
            target_driver.display_name()
        )),
    }
}

async fn compare_table_data_mysql(
    manager: &ConnectionManager,
    source_connection: &str,
    source_database: &str,
    target_connection: &str,
    target_database: &str,
    tables: Option<Vec<String>>,
    include_deletes: bool,
) -> Result<DataDiff> {
    validate_identifier(source_database).map_err(|e| anyhow!("源库名验证失败: {}", e))?;
    validate_identifier(target_database).map_err(|e| anyhow!("目标库名验证失败: {}", e))?;

    let source_columns = load_table_columns(manager, source_connection, source_database).await?;
    let target_columns = load_table_columns(manager, target_connection, target_database).await?;
    let source_keys = load_primary_keys(manager, source_connection, source_database).await?;
    let target_keys = load_primary_keys(manager, target_connection, target_database).await?;

    // 两边都存在的表，按名排序保证输出稳定；传入白名单时只保留选中的表
    let mut common_tables: Vec<String> = source_columns
        .keys()
        .filter(|name| target_columns.contains_key(*name))
        .cloned()
        .collect();
    if let Some(selected) = &tables {
        let selected_set: HashSet<&str> = selected.iter().map(|s| s.as_str()).collect();
        common_tables.retain(|name| selected_set.contains(name.as_str()));
    }
    common_tables.sort();

    let source_snapshot = manager.connection_snapshot(source_connection).await?;
    let source_pool = source_snapshot.pool.as_mysql("数据对比")?;
    let target_snapshot = manager.connection_snapshot(target_connection).await?;
    let target_pool = target_snapshot.pool.as_mysql("数据对比")?;

    let mut diff = DataDiff {
        source_database: source_database.to_string(),
        target_database: target_database.to_string(),
        tables: Vec::new(),
        summary: DataDiffSummary::default(),
    };

    for table in common_tables {
        let source_cols = &source_columns[&table];
        let target_col_types: HashMap<&str, &str> = target_columns[&table]
            .iter()
            .map(|c| (c.name.as_str(), c.data_type.as_str()))
            .collect();

        // 公共列：以源库顺序为准，取两侧都存在的非生成列，类型取源库定义
        let common_cols: Vec<DataColumn> = source_cols
            .iter()
            .filter(|c| target_col_types.contains_key(c.name.as_str()))
            .cloned()
            .collect();
        if common_cols.is_empty() {
            diff.tables.push(skipped_table(&table, "两侧没有可对比的公共列"));
            diff.summary.compared_tables += 1;
            continue;
        }

        // 主键：两侧主键列序列完全一致、且都落在公共列内才可精确对比
        let source_pk = source_keys.get(&table).cloned().unwrap_or_default();
        let target_pk = target_keys.get(&table).cloned().unwrap_or_default();
        let common_names: HashSet<&str> = common_cols.iter().map(|c| c.name.as_str()).collect();
        let keyed = !source_pk.is_empty()
            && source_pk == target_pk
            && source_pk.iter().all(|k| common_names.contains(k.as_str()));

        // 预检：行数与内容指纹一致的表直接跳过
        let source_qualified = qualified_name(source_database, &table);
        let target_qualified = qualified_name(target_database, &table);
        let fingerprint_expr = fingerprint_expression(&common_cols);
        let (source_count, source_checksum) =
            table_fingerprint(source_pool, &source_qualified, &fingerprint_expr).await?;
        let (target_count, target_checksum) =
            table_fingerprint(target_pool, &target_qualified, &fingerprint_expr).await?;

        if source_count == target_count && source_checksum == target_checksum {
            diff.summary.identical_tables += 1;
            continue;
        }

        let mut table_diff = if keyed {
            compare_keyed(
                &table,
                source_pool,
                target_pool,
                &source_qualified,
                &target_qualified,
                &common_cols,
                &source_pk,
                include_deletes,
            )
            .await?
        } else {
            compare_non_keyed(
                &table,
                source_pool,
                target_pool,
                &source_qualified,
                &target_qualified,
                &common_cols,
            )
            .await?
        };
        table_diff.keyed = keyed;

        if table_diff.skipped_reason.is_none() {
            diff.summary.inserted_rows += table_diff.inserted_rows;
            diff.summary.updated_rows += table_diff.updated_rows;
            diff.summary.deleted_rows += table_diff.deleted_rows;
        }
        diff.summary.compared_tables += 1;
        diff.tables.push(table_diff);
    }

    Ok(diff)
}

/// 读取一个库的列元数据：表名 -> 非生成列（名称 + 类型）
async fn load_table_columns(
    manager: &ConnectionManager,
    connection_id: &str,
    database: &str,
) -> Result<HashMap<String, Vec<DataColumn>>> {
    validate_identifier(database).map_err(|e| anyhow!("数据库名验证失败: {}", e))?;

    let snapshot = manager.connection_snapshot(connection_id).await?;
    let pool = snapshot.pool.as_mysql("数据对比")?;

    let rows: Vec<(String, String, String, String)> = with_metadata_timeout(
        sqlx::query_as(
            "SELECT TABLE_NAME, COLUMN_NAME, DATA_TYPE, EXTRA
             FROM INFORMATION_SCHEMA.COLUMNS
             WHERE TABLE_SCHEMA = ?
             ORDER BY TABLE_NAME ASC, ORDINAL_POSITION ASC",
        )
        .bind(database)
        .fetch_all(pool),
    )
    .await?;

    let mut tables: HashMap<String, Vec<DataColumn>> = HashMap::new();
    for (table, name, data_type, extra) in rows {
        // 生成列（GENERATED ALWAYS / VIRTUAL）无法被 INSERT/UPDATE，排除出对比范围
        if extra.to_uppercase().contains("GENERATED") {
            continue;
        }
        tables.entry(table).or_default().push(DataColumn {
            name,
            data_type: data_type.to_lowercase(),
        });
    }
    Ok(tables)
}

/// 读取一个库各表的主键列序列
async fn load_primary_keys(
    manager: &ConnectionManager,
    connection_id: &str,
    database: &str,
) -> Result<HashMap<String, Vec<String>>> {
    validate_identifier(database).map_err(|e| anyhow!("数据库名验证失败: {}", e))?;

    let snapshot = manager.connection_snapshot(connection_id).await?;
    let pool = snapshot.pool.as_mysql("数据对比")?;

    let rows: Vec<(String, String)> = with_metadata_timeout(
        sqlx::query_as(
            "SELECT TABLE_NAME, COLUMN_NAME
             FROM INFORMATION_SCHEMA.KEY_COLUMN_USAGE
             WHERE TABLE_SCHEMA = ? AND CONSTRAINT_NAME = 'PRIMARY'
             ORDER BY TABLE_NAME ASC, ORDINAL_POSITION ASC",
        )
        .bind(database)
        .fetch_all(pool),
    )
    .await?;

    let mut keys: HashMap<String, Vec<String>> = HashMap::new();
    for (table, column) in rows {
        keys.entry(table).or_default().push(column);
    }
    Ok(keys)
}

/// 读取一个库各基表的估算行数（InnoDB 为估算值，仅供选择表时参考）
async fn load_table_row_estimates(
    manager: &ConnectionManager,
    connection_id: &str,
    database: &str,
) -> Result<HashMap<String, Option<i64>>> {
    validate_identifier(database).map_err(|e| anyhow!("数据库名验证失败: {}", e))?;

    let snapshot = manager.connection_snapshot(connection_id).await?;
    let pool = snapshot.pool.as_mysql("数据对比")?;

    let rows: Vec<(String, Option<i64>)> = with_metadata_timeout(
        sqlx::query_as(
            // TABLE_ROWS 是 BIGINT UNSIGNED，CAST 成 SIGNED 以匹配 i64 解码
            "SELECT TABLE_NAME, CAST(TABLE_ROWS AS SIGNED)
             FROM INFORMATION_SCHEMA.TABLES
             WHERE TABLE_SCHEMA = ? AND TABLE_TYPE = 'BASE TABLE'",
        )
        .bind(database)
        .fetch_all(pool),
    )
    .await?;

    Ok(rows.into_iter().collect())
}

/// 共有表清单条目：供用户在执行数据对比前勾选
#[derive(Debug, Clone, Serialize)]
pub struct CommonTableInfo {
    pub name: String,
    /// 源库估算行数（InnoDB 为估算值，可能缺失）
    pub source_rows: Option<i64>,
    /// 目标库估算行数
    pub target_rows: Option<i64>,
    /// 是否可按主键精确对比（false 表示仅能追加式 INSERT）
    pub keyed: bool,
    /// 无公共列等无法对比的表
    pub skipped: bool,
}

/// 列出两个库的共有表及其元信息，供数据对比前勾选
pub async fn list_common_tables(
    manager: &ConnectionManager,
    source_connection: &str,
    source_database: &str,
    target_connection: &str,
    target_database: &str,
) -> Result<Vec<CommonTableInfo>> {
    let source_driver = manager.driver_of(source_connection).await?;
    let target_driver = manager.driver_of(target_connection).await?;
    if source_driver != DriverKind::MySql || target_driver != DriverKind::MySql {
        return Err(anyhow!(
            "数据对比暂仅支持 MySQL：源为 {}，目标为 {}",
            source_driver.display_name(),
            target_driver.display_name()
        ));
    }
    validate_identifier(source_database).map_err(|e| anyhow!("源库名验证失败: {}", e))?;
    validate_identifier(target_database).map_err(|e| anyhow!("目标库名验证失败: {}", e))?;

    let source_columns = load_table_columns(manager, source_connection, source_database).await?;
    let target_columns = load_table_columns(manager, target_connection, target_database).await?;
    let source_keys = load_primary_keys(manager, source_connection, source_database).await?;
    let target_keys = load_primary_keys(manager, target_connection, target_database).await?;
    let source_rows = load_table_row_estimates(manager, source_connection, source_database).await?;
    let target_rows = load_table_row_estimates(manager, target_connection, target_database).await?;

    let mut names: Vec<String> = source_columns
        .keys()
        .filter(|name| target_columns.contains_key(*name))
        .cloned()
        .collect();
    names.sort();

    let mut tables = Vec::with_capacity(names.len());
    for name in names {
        let source_cols = &source_columns[&name];
        let target_col_names: HashSet<&str> = target_columns[&name]
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        let common_count = source_cols
            .iter()
            .filter(|c| target_col_names.contains(c.name.as_str()))
            .count();

        let source_pk = source_keys.get(&name).cloned().unwrap_or_default();
        let target_pk = target_keys.get(&name).cloned().unwrap_or_default();
        // 主键列是否落在公共列内：需要知道公共列名集合
        let common_names: HashSet<&str> = source_cols
            .iter()
            .filter(|c| target_col_names.contains(c.name.as_str()))
            .map(|c| c.name.as_str())
            .collect();
        let keyed = !source_pk.is_empty()
            && source_pk == target_pk
            && source_pk.iter().all(|k| common_names.contains(k.as_str()));

        tables.push(CommonTableInfo {
            source_rows: source_rows.get(&name).cloned().flatten(),
            target_rows: target_rows.get(&name).cloned().flatten(),
            keyed,
            skipped: common_count == 0,
            name,
        });
    }
    Ok(tables)
}

/// 表的指纹查询：行数 + 全行 CRC32 异或（行序无关；NULL 列退化为空串参与哈希）
async fn table_fingerprint(
    pool: &MySqlPool,
    qualified: &str,
    fingerprint_expr: &str,
) -> Result<(i64, u64)> {
    let sql = format!(
        "SELECT COUNT(*), CAST(COALESCE(BIT_XOR(CRC32(CONCAT_WS('#', {}))), 0) AS UNSIGNED) FROM {}",
        fingerprint_expr, qualified
    );
    let (count, checksum): (i64, u64) = sqlx::query_as(&sql)
        .fetch_one(pool)
        .await
        .map_err(|e| anyhow!("读取表指纹失败（{}）：{}", qualified, e))?;
    Ok((count, checksum))
}

/// 主键相同但内容不同的更新集合：主键值 → (差异列名, 源库格式化新值)
type KeyedUpdates = Vec<(Vec<String>, Vec<(String, String)>)>;

/// 按主键 keyset 分页流式对比：两侧都按主键排序，双指针归并
#[allow(clippy::too_many_arguments)]
async fn compare_keyed(
    table: &str,
    source_pool: &MySqlPool,
    target_pool: &MySqlPool,
    source_qualified: &str,
    target_qualified: &str,
    cols: &[DataColumn],
    pk: &[String],
    include_deletes: bool,
) -> Result<DataTableDiff> {
    let select = select_expression(cols);
    let order = pk.iter().map(|c| quote(c)).collect::<Vec<_>>().join(", ");

    let mut source_cursor = KeyedCursor::new();
    let mut target_cursor = KeyedCursor::new();
    let mut inserts: Vec<Vec<String>> = Vec::new();
    let mut updates: KeyedUpdates = Vec::new();
    let mut deletes: Vec<Vec<String>> = Vec::new();

    loop {
        let source_head = source_cursor
            .peek(source_pool, source_qualified, &select, pk, &order)
            .await?;
        let target_head = target_cursor
            .peek(target_pool, target_qualified, &select, pk, &order)
            .await?;

        match (source_head, target_head) {
            (None, None) => break,
            (Some(source_row), None) => {
                inserts.push(source_row.values);
                source_cursor.advance();
            }
            (None, Some(target_row)) => {
                // 删除计数始终统计（UI 展示用），语句是否生成由 build_diff 按开关决定
                deletes.push(target_row.key);
                target_cursor.advance();
            }
            (Some(source_row), Some(target_row)) => match compare_keys(&source_row.key, &target_row.key) {
                Ordering::Less => {
                    inserts.push(source_row.values);
                    source_cursor.advance();
                }
                Ordering::Greater => {
                    deletes.push(target_row.key);
                    target_cursor.advance();
                }
                Ordering::Equal => {
                    emit_update_if_changed(cols, &source_row, &target_row, &mut updates);
                    source_cursor.advance();
                    target_cursor.advance();
                }
            },
        }
    }

    Ok(build_diff(table, cols, pk, inserts, updates, deletes, None, include_deletes))
}

/// keyset 分页游标：缓冲区耗尽且未读尽时，按上一条主键取下一页
struct KeyedCursor {
    buffer: VecDeque<KeyedRow>,
    last_key: Option<Vec<String>>,
    exhausted: bool,
}

#[derive(Clone)]
struct KeyedRow {
    key: Vec<String>,
    values: Vec<String>,
}

impl KeyedCursor {
    fn new() -> Self {
        Self {
            buffer: VecDeque::new(),
            last_key: None,
            exhausted: false,
        }
    }

    /// 预览下一行（克隆返回、不消费）；缓冲区为空时按需拉取下一页
    async fn peek(
        &mut self,
        pool: &MySqlPool,
        qualified: &str,
        select: &str,
        pk: &[String],
        order: &str,
    ) -> Result<Option<KeyedRow>> {
        while self.buffer.is_empty() && !self.exhausted {
            let mut sql = format!("SELECT {} FROM {}", select, qualified);
            if let Some(last) = &self.last_key {
                let tuple = pk.iter().map(|c| quote(c)).collect::<Vec<_>>().join(", ");
                let literals = last
                    .iter()
                    .map(|v| quote_str(v))
                    .collect::<Vec<_>>()
                    .join(", ");
                sql.push_str(&format!(" WHERE ({}) > ({})", tuple, literals));
            }
            sql.push_str(&format!(" ORDER BY {} LIMIT {}", order, KEYSET_CHUNK));

            let rows = fetch_string_rows(pool, &sql).await?;
            if rows.is_empty() {
                self.exhausted = true;
                break;
            }
            for row in rows {
                // 主键列排在最前且不允许 NULL；缺主键值时退化为空串（正常不会发生）
                let key: Vec<String> = row[..pk.len()]
                    .iter()
                    .map(|v| v.clone().unwrap_or_default())
                    .collect();
                let values: Vec<String> =
                    row.into_iter().map(|v| v.unwrap_or_default()).collect();
                self.last_key = Some(key.clone());
                self.buffer.push_back(KeyedRow { key, values });
            }
        }
        Ok(self.buffer.front().cloned())
    }

    /// 消费已预览的当前行
    fn advance(&mut self) {
        self.buffer.pop_front();
    }
}

/// 主键字典序比较；与 MySQL 排序规则的差异见模块注释（失败模式安全）
fn compare_keys(left: &[String], right: &[String]) -> Ordering {
    left.cmp(right)
}

/// 主键相同但内容不同时，收集差异列与格式化后的新值字面量
fn emit_update_if_changed(
    cols: &[DataColumn],
    source_row: &KeyedRow,
    target_row: &KeyedRow,
    updates: &mut KeyedUpdates,
) {
    let mut changed: Vec<(String, String)> = Vec::new();
    for (idx, col) in cols.iter().enumerate() {
        if source_row.values[idx] != target_row.values[idx] {
            changed.push((
                col.name.clone(),
                format_literal(&source_row.values[idx], &col.data_type),
            ));
        }
    }
    if !changed.is_empty() {
        updates.push((source_row.key.clone(), changed));
    }
}

/// 无主键 / 主键不一致：全行指纹哈希对比，仅生成追加式 INSERT
async fn compare_non_keyed(
    table: &str,
    source_pool: &MySqlPool,
    target_pool: &MySqlPool,
    source_qualified: &str,
    target_qualified: &str,
    cols: &[DataColumn],
) -> Result<DataTableDiff> {
    let select = select_expression(cols);
    let empty_pk: Vec<String> = Vec::new();

    let source_rows = match fetch_all_capped(source_pool, source_qualified, &select).await {
        Ok(rows) => rows,
        Err(reason) => return Ok(skipped_table(table, &reason)),
    };
    let target_rows = match fetch_all_capped(target_pool, target_qualified, &select).await {
        Ok(rows) => rows,
        Err(reason) => return Ok(skipped_table(table, &reason)),
    };

    let target_set: HashSet<Vec<String>> = target_rows.iter().cloned().collect();
    let inserts: Vec<Vec<String>> = source_rows
        .into_iter()
        .filter(|row| !target_set.contains(row))
        .collect();

    Ok(build_diff(
        table,
        cols,
        &empty_pk,
        inserts,
        Vec::new(),
        Vec::new(),
        None,
        false,
    ))
}

/// 拉取整表（无主键对比用），行数超限时返回 Err（整表跳过，不输出不完整差异）
async fn fetch_all_capped(
    pool: &MySqlPool,
    qualified: &str,
    select: &str,
) -> std::result::Result<Vec<Vec<String>>, String> {
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut offset: i64 = 0;
    loop {
        let sql = format!(
            "SELECT {} FROM {} LIMIT {} OFFSET {}",
            select, qualified, NON_KEYED_CHUNK, offset
        );
        let chunk = fetch_string_rows(pool, &sql)
            .await
            .map_err(|e| format!("读取表 {} 数据失败：{}", qualified, e))?;
        if chunk.is_empty() {
            break;
        }
        offset += chunk.len() as i64;
        rows.extend(
            chunk
                .into_iter()
                .map(|row| row.into_iter().map(|v| v.unwrap_or_default()).collect()),
        );
        if rows.len() > NON_KEYED_ROW_CAP {
            return Err(format!(
                "无主键表 {} 行数超过 {}，已跳过对比（建议先定义主键）",
                qualified, NON_KEYED_ROW_CAP
            ));
        }
    }
    Ok(rows)
}

/// 通用取数：所有列均为服务端文本（CAST/HEX），统一按 Option<String> 解码
async fn fetch_string_rows(pool: &MySqlPool, sql: &str) -> Result<Vec<Vec<Option<String>>>> {
    let rows = sqlx::query(sql).fetch_all(pool).await?;
    let width = rows.first().map(|r| r.len()).unwrap_or(0);
    let mut result = Vec::with_capacity(rows.len());
    for row in rows {
        let mut values = Vec::with_capacity(width);
        for i in 0..width {
            values.push(
                row.try_get::<Option<String>, _>(i)
                    .map_err(|e| anyhow!("读取行数据失败：{}", e))?,
            );
        }
        result.push(values);
    }
    Ok(result)
}

/// 组装单表差异（含语句生成）；table 由调用方在结果上回填
#[allow(clippy::too_many_arguments)]
fn build_diff(
    table: &str,
    cols: &[DataColumn],
    pk: &[String],
    inserts: Vec<Vec<String>>,
    updates: KeyedUpdates,
    deletes: Vec<Vec<String>>,
    skipped_reason: Option<String>,
    include_deletes: bool,
) -> DataTableDiff {
    DataTableDiff {
        name: table.to_string(),
        keyed: !pk.is_empty(),
        inserted_rows: inserts.len(),
        updated_rows: updates.len(),
        deleted_rows: deletes.len(),
        insert_statements: insert_statements(table, cols, &inserts),
        update_statements: updates
            .iter()
            .map(|(key, changed)| update_statement(table, pk, key, changed))
            .collect(),
        delete_statements: if include_deletes {
            deletes.iter().map(|key| delete_statement(table, pk, key)).collect()
        } else {
            Vec::new()
        },
        skipped_reason,
    }
}

fn skipped_table(table: &str, reason: &str) -> DataTableDiff {
    DataTableDiff {
        name: table.to_string(),
        keyed: false,
        inserted_rows: 0,
        updated_rows: 0,
        deleted_rows: 0,
        insert_statements: Vec::new(),
        update_statements: Vec::new(),
        delete_statements: Vec::new(),
        skipped_reason: Some(reason.to_string()),
    }
}

/// SELECT 表达式：二进制列 HEX，其余 CAST AS CHAR，按源列序别名输出
fn select_expression(cols: &[DataColumn]) -> String {
    cols.iter()
        .map(|c| format!("{} AS {}", value_expression(c), quote(&c.name)))
        .collect::<Vec<_>>()
        .join(", ")
}

/// 指纹表达式：与取值口径一致的列表达式列表
fn fingerprint_expression(cols: &[DataColumn]) -> String {
    cols.iter()
        .map(value_expression)
        .collect::<Vec<_>>()
        .join(", ")
}

fn value_expression(col: &DataColumn) -> String {
    if is_binary_type(&col.data_type) {
        format!("HEX({})", quote(&col.name))
    } else {
        format!("CAST({} AS CHAR)", quote(&col.name))
    }
}

fn is_binary_type(data_type: &str) -> bool {
    data_type.contains("blob")
        || data_type.contains("binary")
        || data_type.contains("geometry")
        || data_type == "bit"
        || data_type == "point"
        || data_type == "linestring"
        || data_type == "polygon"
        || data_type.starts_with("multi")
}

/// 单行的格式化值列表
fn row_values(cols: &[DataColumn], row: &[String]) -> String {
    row.iter()
        .zip(cols.iter())
        .map(|(value, col)| format_literal(value, &col.data_type))
        .collect::<Vec<_>>()
        .join(", ")
}

/// 多行 INSERT，按行数与近似字节大小切批
fn insert_statements(table: &str, cols: &[DataColumn], rows: &[Vec<String>]) -> Vec<String> {
    if rows.is_empty() {
        return Vec::new();
    }
    let column_list = cols
        .iter()
        .map(|c| quote(&c.name))
        .collect::<Vec<_>>()
        .join(", ");

    let mut statements = Vec::new();
    let mut batch: Vec<String> = Vec::new();
    let mut batch_bytes = 0usize;
    let flush = |batch: &mut Vec<String>, statements: &mut Vec<String>| {
        if !batch.is_empty() {
            statements.push(format!(
                "INSERT INTO {} ({}) VALUES\n  {};",
                quote(table),
                column_list,
                batch.join(",\n  ")
            ));
            batch.clear();
        }
    };

    for row in rows {
        // 每行包一层括号，多行以逗号相连
        let values = format!("({})", row_values(cols, row));
        batch_bytes += values.len();
        batch.push(values);
        if batch.len() >= INSERT_BATCH_ROWS || batch_bytes >= INSERT_BATCH_BYTES {
            flush(&mut batch, &mut statements);
            batch_bytes = 0;
        }
    }
    flush(&mut batch, &mut statements);
    statements
}

fn update_statement(
    table: &str,
    pk: &[String],
    key: &[String],
    changed: &[(String, String)],
) -> String {
    let set = changed
        .iter()
        .map(|(name, literal)| format!("{} = {}", quote(name), literal))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "UPDATE {} SET {} WHERE {};",
        quote(table),
        set,
        where_clause(pk, key)
    )
}

fn delete_statement(table: &str, pk: &[String], key: &[String]) -> String {
    format!(
        "DELETE FROM {} WHERE {} LIMIT 1;",
        quote(table),
        where_clause(pk, key)
    )
}

fn where_clause(pk: &[String], key: &[String]) -> String {
    pk.iter()
        .zip(key.iter())
        .map(|(name, value)| format!("{} = {}", quote(name), quote_str(value)))
        .collect::<Vec<_>>()
        .join(" AND ")
}

/// 把文本取回的值还原为 SQL 字面量：二进制列 0x 十六进制，其余单引号字符串
fn format_literal(value: &str, data_type: &str) -> String {
    if is_binary_type(data_type) {
        format!("0x{}", value)
    } else {
        quote_str(value)
    }
}

fn quote_str(value: &str) -> String {
    format!("'{}'", escape_string(value))
}

fn quote(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

fn qualified_name(database: &str, table: &str) -> String {
    format!("{}.{}", quote(database), quote(table))
}

#[cfg(test)]
mod tests {
    use super::*;
    use auroradb_core::connection::{
        ConnectionConfig, ConnectionRequest, PoolConfig, SafetyMode, SslConfig,
    };

    fn col(name: &str, data_type: &str) -> DataColumn {
        DataColumn {
            name: name.to_string(),
            data_type: data_type.to_string(),
        }
    }

    #[test]
    fn value_expression_hex_for_binary() {
        assert_eq!(value_expression(&col("payload", "blob")), "HEX(`payload`)");
        assert_eq!(value_expression(&col("flag", "bit")), "HEX(`flag`)");
        assert_eq!(
            value_expression(&col("name", "varchar")),
            "CAST(`name` AS CHAR)"
        );
    }

    #[test]
    fn insert_statement_escapes_and_hex() {
        let cols = vec![
            col("id", "int"),
            col("name", "varchar"),
            col("bin", "varbinary"),
        ];
        let rows = vec![
            vec!["1".to_string(), "it''s".to_string(), "FF".to_string()],
            vec!["2".to_string(), "a'b\nc".to_string(), String::new()],
        ];
        let statements = insert_statements("tbl", &cols, &rows);
        assert_eq!(statements.len(), 1);
        let sql = &statements[0];
        assert!(sql.starts_with("INSERT INTO `tbl` (`id`, `name`, `bin`) VALUES"));
        assert!(sql.contains("'it''''s'"));
        assert!(sql.contains("0xFF"));
        assert!(sql.contains("'a''b\\nc'"));
        assert!(sql.ends_with(";"));
    }

    #[test]
    fn insert_statement_splits_on_row_count() {
        let cols = vec![col("id", "int")];
        let rows: Vec<Vec<String>> = (0..120).map(|i| vec![i.to_string()]).collect();
        let statements = insert_statements("tbl", &cols, &rows);
        assert_eq!(statements.len(), 3); // 50 + 50 + 20
    }

    #[test]
    fn update_and_delete_statements_use_composite_pk() {
        let pk = vec!["a".to_string(), "b".to_string()];
        let changed = vec![("name".to_string(), "'new'".to_string())];
        let sql = update_statement("tbl", &pk, &["1".to_string(), "x".to_string()], &changed);
        assert_eq!(
            sql,
            "UPDATE `tbl` SET `name` = 'new' WHERE `a` = '1' AND `b` = 'x';"
        );
        let sql = delete_statement("tbl", &pk, &["1".to_string(), "x".to_string()]);
        assert_eq!(
            sql,
            "DELETE FROM `tbl` WHERE `a` = '1' AND `b` = 'x' LIMIT 1;"
        );
    }

    #[test]
    fn format_literal_handles_binary_and_text() {
        assert_eq!(format_literal("DEADBEEF", "varbinary"), "0xDEADBEEF");
        assert_eq!(format_literal("a'b", "varchar"), "'a''b'");
        assert_eq!(format_literal("line\n", "text"), "'line\\n'");
    }

    #[test]
    fn select_expression_aliases_by_column_order() {
        let cols = vec![col("id", "bigint"), col("data", "tinyblob")];
        assert_eq!(
            select_expression(&cols),
            "CAST(`id` AS CHAR) AS `id`, HEX(`data`) AS `data`"
        );
    }

    #[test]
    fn qualified_name_quotes_both_parts() {
        assert_eq!(qualified_name("db`x", "t`y"), "`db``x`.`t``y`");
    }

    // ===== 真实 MySQL 集成测试 =====

    /// 真实 MySQL 测试连接夹具：环境变量 AURORADB_TEST_MYSQL_HOST/PORT/USER/PASSWORD/DATABASE，
    /// 未配置时静默跳过。返回（管理器，连接 ID，配置库名）。
    async fn mysql_test_connection() -> Option<(
        ConnectionManager,
        String,
        String,
    )> {
        let host = std::env::var("AURORADB_TEST_MYSQL_HOST").ok()?;
        let port = std::env::var("AURORADB_TEST_MYSQL_PORT").ok()?.parse::<u16>().ok()?;
        let username = std::env::var("AURORADB_TEST_MYSQL_USER").ok()?;
        let password = std::env::var("AURORADB_TEST_MYSQL_PASSWORD").unwrap_or_default();
        let database = std::env::var("AURORADB_TEST_MYSQL_DATABASE").ok()?;

        let manager = ConnectionManager::new();
        let id = manager
            .connect(ConnectionRequest {
                config: ConnectionConfig {
                    id: "qa-data-diff".to_string(),
                    name: "qa-data-diff".to_string(),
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

    /// 在指定库上建表并写入初始行（两侧同构）
    async fn seed_table(
        manager: &ConnectionManager,
        id: &str,
        database: &str,
        table: &str,
        rows: &[(&str, &str, &str)],
    ) {
        manager
            .execute(
                id,
                database,
                &format!(
                    "CREATE TABLE {database}.`{table}` (
                        id INT PRIMARY KEY,
                        name VARCHAR(64) NOT NULL,
                        bin VARBINARY(16)
                    )"
                ),
            )
            .await
            .unwrap();
        for (row_id, name, bin) in rows {
            manager
                .execute(
                    id,
                    database,
                    &format!(
                        "INSERT INTO {database}.`{table}` (id, name, bin)
                         VALUES ({row_id}, '{}', _binary 0x{bin})",
                        name.replace('\'', "''")
                    ),
                )
                .await
                .unwrap();
        }
    }

    /// 真实 MySQL 数据对比回归：造差异 → 对比 → 应用 → 幂等复跑 → 删除同步
    #[tokio::test]
    #[ignore = "需要真实 MySQL 测试库：设置 AURORADB_TEST_MYSQL_* 后执行 cargo test -- --ignored"]
    async fn mysql_data_diff_roundtrip() {
        let Some((manager, id, _config_db)) = mysql_test_connection().await else {
            return;
        };
        let pid = std::process::id();
        let source_db = format!("qa_dd_src_{pid}");
        let target_db = format!("qa_dd_tgt_{pid}");

        // 准备两个临时库，结束后清理
        manager
            .execute(&id, &source_db, &format!("DROP DATABASE IF EXISTS `{source_db}`"))
            .await
            .unwrap();
        manager
            .execute(&id, &target_db, &format!("DROP DATABASE IF EXISTS `{target_db}`"))
            .await
            .unwrap();
        manager
            .execute(&id, &source_db, &format!("CREATE DATABASE `{source_db}`"))
            .await
            .unwrap();
        manager
            .execute(&id, &target_db, &format!("CREATE DATABASE `{target_db}`"))
            .await
            .unwrap();

        let table = "orders";
        let shared: Vec<(&str, &str, &str)> = vec![
            ("1", "alpha", "AA"),
            ("2", "beta", "0203"),
            ("3", "gamma", ""),
        ];
        seed_table(&manager, &id, &source_db, table, &shared).await;
        seed_table(&manager, &id, &target_db, table, &shared).await;

        // 源库：新增一行；修改一行
        manager
            .execute(
                &id,
                &source_db,
                &format!("INSERT INTO {source_db}.`{table}` (id, name, bin) VALUES (4, 'delta', 0xABCDEF)"),
            )
            .await
            .unwrap();
        manager
            .execute(
                &id,
                &source_db,
                &format!("UPDATE {source_db}.`{table}` SET name = 'beta2' WHERE id = 2"),
            )
            .await
            .unwrap();
        // 目标库：多一行（待删除）
        manager
            .execute(
                &id,
                &target_db,
                &format!("INSERT INTO {target_db}.`{table}` (id, name, bin) VALUES (5, 'zeta', 0x01)"),
            )
            .await
            .unwrap();
        // 目标库：无主键表，缺一行（仅追加式 INSERT）
        manager
            .execute(&id, &source_db, &format!("CREATE TABLE {source_db}.`no_pk` (k INT, v TEXT)"))
            .await
            .unwrap();
        manager
            .execute(&id, &target_db, &format!("CREATE TABLE {target_db}.`no_pk` (k INT, v TEXT)"))
            .await
            .unwrap();
        manager
            .execute(
                &id,
                &source_db,
                &format!("INSERT INTO {source_db}.`no_pk` VALUES (7, 'only-in-source')"),
            )
            .await
            .unwrap();

        // 对比（不含 DELETE，全部共有表）
        let diff = compare_table_data(&manager, &id, &source_db, &id, &target_db, None, false)
            .await
            .unwrap();

        // 共有表清单：表名、keyed/skipped 判定与行数解码（TABLE_ROWS 为 BIGINT UNSIGNED）
        let common = list_common_tables(&manager, &id, &source_db, &id, &target_db)
            .await
            .unwrap();
        let common_names: Vec<&str> = common.iter().map(|t| t.name.as_str()).collect();
        assert!(common_names.contains(&"orders"), "应有 orders: {:?}", common_names);
        assert!(common_names.contains(&"no_pk"));
        let orders_info = common.iter().find(|t| t.name == "orders").unwrap();
        assert!(orders_info.keyed);
        let no_pk_info = common.iter().find(|t| t.name == "no_pk").unwrap();
        assert!(!no_pk_info.keyed);
        assert!(!no_pk_info.skipped);
        assert!(orders_info.source_rows.unwrap() >= 3, "估算行数应可解码");

        let keyed = diff
            .tables
            .iter()
            .find(|t| t.name == table)
            .expect("orders 表应参与对比");
        assert!(keyed.keyed, "orders 应按主键精确对比");
        assert_eq!(keyed.inserted_rows, 1, "应发现 1 行待插入");
        assert_eq!(keyed.updated_rows, 1, "应发现 1 行待更新");
        assert_eq!(keyed.deleted_rows, 1, "应发现 1 行待删除（仅计数）");
        assert!(keyed.delete_statements.is_empty(), "未勾选时不应生成 DELETE");
        assert!(keyed.insert_statements.iter().any(|s| s.contains("0xABCDEF")));
        assert!(keyed.update_statements.iter().any(|s| s.contains("'beta2'")));

        let non_keyed = diff
            .tables
            .iter()
            .find(|t| t.name == "no_pk")
            .expect("no_pk 表应参与对比");
        assert!(!non_keyed.keyed);
        assert_eq!(non_keyed.inserted_rows, 1);
        assert_eq!(non_keyed.update_statements.len(), 0);
        assert_eq!(non_keyed.delete_statements.len(), 0);

        // 应用（先不删目标库多余行）
        let groups: Vec<DataApplyGroup> = diff
            .tables
            .iter()
            .filter(|t| t.skipped_reason.is_none())
            .map(|t| DataApplyGroup {
                table: t.name.clone(),
                statements: [
                    t.insert_statements.clone(),
                    t.update_statements.clone(),
                    t.delete_statements.clone(),
                ]
                .concat(),
            })
            .filter(|g| !g.statements.is_empty())
            .collect();
        let mut applied_statements = 0usize;
        for group in &groups {
            manager
                .begin_transaction(&id)
                .await
                .unwrap();
            for sql in &group.statements {
                manager
                    .execute(&id, &target_db, sql)
                    .await
                    .unwrap_or_else(|e| panic!("语句执行失败: {} ({e})", sql));
                applied_statements += 1;
            }
            manager.commit_transaction(&id).await.unwrap();
        }
        assert_eq!(applied_statements, 3, "应执行 2 条 INSERT（含 no_pk）+ 1 条 UPDATE");

        // 复跑：不删多余行时应报告 1 行待删除；勾选 DELETE 后应完全一致
        let diff2 = compare_table_data(&manager, &id, &source_db, &id, &target_db, None, false)
            .await
            .unwrap();
        let keyed2 = diff2.tables.iter().find(|t| t.name == table).unwrap();
        assert_eq!(keyed2.inserted_rows, 0);
        assert_eq!(keyed2.updated_rows, 0);
        assert_eq!(keyed2.deleted_rows, 1);
        assert_eq!(diff2.summary.identical_tables, 1, "no_pk 表应判定一致");

        // 白名单：只对比 orders 时，no_pk 不参与
        let only_orders = compare_table_data(
            &manager,
            &id,
            &source_db,
            &id,
            &target_db,
            Some(vec![table.to_string()]),
            false,
        )
        .await
        .unwrap();
        assert_eq!(only_orders.tables.len(), 1);
        assert_eq!(only_orders.tables[0].name, table);

        let diff3 = compare_table_data(&manager, &id, &source_db, &id, &target_db, None, true)
            .await
            .unwrap();
        let keyed3 = diff3.tables.iter().find(|t| t.name == table).unwrap();
        assert_eq!(keyed3.delete_statements.len(), 1);
        for sql in &keyed3.delete_statements {
            manager.execute(&id, &target_db, sql).await.unwrap();
        }

        // 最终幂等：数据完全一致，无任何差异表
        let diff4 = compare_table_data(&manager, &id, &source_db, &id, &target_db, None, true)
            .await
            .unwrap();
        assert!(diff4.tables.is_empty(), "同步后不应再有差异表: {:?}", diff4.tables);
        assert_eq!(diff4.summary.identical_tables, 2);

        // 清理临时库
        manager
            .execute(&id, &source_db, &format!("DROP DATABASE IF EXISTS `{source_db}`"))
            .await
            .unwrap();
        manager
            .execute(&id, &target_db, &format!("DROP DATABASE IF EXISTS `{target_db}`"))
            .await
            .unwrap();
        manager.disconnect(&id).await.unwrap();
    }
}
