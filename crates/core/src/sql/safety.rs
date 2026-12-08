//! SQL 执行安全守卫：按连接访问模式拦截危险语句。
//!
//! - `ReadOnly`：只放行查询类语句（fail-closed：无法识别的语句一律拒绝）；
//! - `Safe`：拦截不带 WHERE 的 UPDATE/DELETE，以及 TRUNCATE/DROP/LOAD DATA/
//!   `SELECT ... INTO OUTFILE`/CALL 等可能批量破坏数据或读写服务器文件的语句。
//!
//! 优先用 sqlparser 解析；遇到 MySQL 特有语法解析失败时，退化为首关键字判断。

use std::ops::ControlFlow;

use anyhow::{anyhow, Result};
use sqlparser::ast::{
    Expr, Query, Select, SetExpr, Statement, UtilityOption, Value, Visit, Visitor,
};
use sqlparser::dialect::{MySqlDialect, PostgreSqlDialect, SQLiteDialect};
use sqlparser::parser::Parser;

use crate::connection::driver::DriverKind;
use crate::connection::types::SafetyMode;

pub const READ_ONLY_MESSAGE: &str = "当前连接为只读模式，已阻止执行非查询语句";
pub const SAFE_MODE_MESSAGE: &str =
    "当前连接已开启安全模式，已阻止可能造成批量数据损坏的语句（不带 WHERE 的 UPDATE/DELETE、TRUNCATE、DROP、LOAD DATA、SELECT ... INTO OUTFILE 等）";

/// 只读模式下解析失败时的兜底放行关键字
///
/// 不含 `WITH`：CTE 可以前缀 DELETE/UPDATE，兜底模式下无法判定其后真实动作，按 fail-closed 拒绝。
const READ_ONLY_KEYWORDS: &[&str] = &[
    "SELECT",
    "SHOW",
    "DESC",
    "DESCRIBE",
    "EXPLAIN",
    "USE",
    "SET",
    "TABLE",
    "VALUES",
    "BEGIN",
    "START",
    "COMMIT",
    "ROLLBACK",
    "SAVEPOINT",
    "RELEASE",
];

/// 校验 SQL 是否允许在当前访问模式下执行（MySQL 方言，兼容旧调用点）。
pub fn enforce(mode: SafetyMode, sql: &str) -> Result<()> {
    enforce_for(mode, sql, DriverKind::MySql)
}

/// 按驱动方言校验 SQL 是否允许在当前访问模式下执行。
///
/// 方言只影响解析器选择与 MySQL 专属的兜底规则（可执行注释、`INTO OUTFILE` 等），
/// 拦截语义本身与驱动无关。
pub fn enforce_for(mode: SafetyMode, sql: &str, driver: DriverKind) -> Result<()> {
    if mode == SafetyMode::Off {
        return Ok(());
    }

    enforce_statement(mode, sql, driver)?;

    // MySQL 可执行注释（`/*!...*/`、`/*!50000 ...*/`）会被服务端当作真实 SQL 执行，
    // 但普通切分/解析会把整段当作注释丢弃；这里逐个取出注释体，按普通语句同样校验，
    // 否则 `/*!50000 DROP TABLE t*/` 可以绕过只读/安全模式。PG 不执行该语法，跳过。
    if driver == DriverKind::MySql {
        for body in executable_comment_bodies(sql) {
            enforce_statement(mode, &body, driver)?;
        }
    }
    Ok(())
}

/// 对一段普通 SQL 文本执行模式校验（不含可执行注释的展开）
fn enforce_statement(mode: SafetyMode, sql: &str, driver: DriverKind) -> Result<()> {
    // 破坏性语句用文本级判定，解析成功与否都要拦（`TRUNCATE`/`DROP` 等
    // 在 sqlparser 里没有统一的"危险"标记，逐变体匹配容易漏）
    if has_destructive_statement(sql, driver) {
        return Err(anyhow!(match mode {
            SafetyMode::ReadOnly => READ_ONLY_MESSAGE,
            _ => SAFE_MODE_MESSAGE,
        }));
    }

    match parse_statements(driver, sql) {
        Ok(statements) => check_statements(mode, &statements),
        Err(_) => check_by_keyword(mode, sql),
    }
}

/// 按驱动方言解析 SQL（返回错误交由调用方决定是否退化为关键字判断）
fn parse_statements(
    driver: DriverKind,
    sql: &str,
) -> std::result::Result<Vec<Statement>, sqlparser::parser::ParserError> {
    match driver {
        DriverKind::MySql => Parser::parse_sql(&MySqlDialect {}, sql),
        DriverKind::Postgres => Parser::parse_sql(&PostgreSqlDialect {}, sql),
        DriverKind::Sqlite => Parser::parse_sql(&SQLiteDialect {}, sql),
    }
}

/// 提取 MySQL 可执行注释（`/*! ... */`，版本号可选）中的语句体。
///
/// 扫描时尊重字符串/反引号与行注释，避免把字符串或普通注释里的 `/*!` 误判成可执行注释。
fn executable_comment_bodies(sql: &str) -> Vec<String> {
    let mut bodies = Vec::new();
    let mut quote: Option<char> = None;
    let mut chars = sql.char_indices().peekable();

    while let Some((_, c)) = chars.next() {
        if let Some(q) = quote {
            if c == '\\' && q != '`' {
                // 字符串里的转义字符：连同下一个字符一起跳过（MySQL 默认开启反斜杠转义）
                chars.next();
            } else if c == q {
                // 连续两个引号是转义后的引号本身，不结束字符串
                if chars.peek().map(|&(_, next)| next) == Some(q) {
                    chars.next();
                } else {
                    quote = None;
                }
            }
            continue;
        }

        match c {
            '\'' | '"' | '`' => quote = Some(c),
            '-' => {
                let Some(&(_, next)) = chars.peek() else {
                    continue;
                };
                if next != '-' {
                    continue;
                }
                chars.next();
                // MySQL 的 `--` 注释要求后随空白；`1--2` 不是注释，不能把后文当成注释跳过
                let comment_start = chars.peek().map_or(true, |&(_, next)| next.is_whitespace());
                if comment_start {
                    for (_, next) in chars.by_ref() {
                        if next == '\n' {
                            break;
                        }
                    }
                }
            }
            '#' => {
                for (_, next) in chars.by_ref() {
                    if next == '\n' {
                        break;
                    }
                }
            }
            '/' => {
                if chars.peek().map(|&(_, next)| next) != Some('*') {
                    continue;
                }
                chars.next();
                if chars.peek().map(|&(_, next)| next) == Some('!') {
                    // 可执行注释：跳过 `!` 与可选版本号，记录到 `*/` 为止的语句体
                    chars.next();
                    while chars.peek().is_some_and(|&(_, next)| next.is_ascii_digit()) {
                        chars.next();
                    }
                    let body_start = chars.peek().map_or(sql.len(), |&(index, _)| index);
                    let mut body_end = sql.len();
                    while let Some((index, next)) = chars.next() {
                        if next == '*' && chars.peek().map(|&(_, after)| after) == Some('/') {
                            chars.next();
                            body_end = index;
                            break;
                        }
                    }
                    bodies.push(sql[body_start..body_end].to_string());
                } else {
                    // 普通块注释：整段跳过（其中的 `/*!` 不会被服务端执行）
                    let mut prev = '\0';
                    for (_, next) in chars.by_ref() {
                        if prev == '*' && next == '/' {
                            break;
                        }
                        prev = next;
                    }
                }
            }
            _ => {}
        }
    }

    bodies
}

/// 安全模式下额外拦截的破坏性语句：
/// - `TRUNCATE`/`DROP`：整表或整库清除，误执行不可恢复；
/// - `LOAD`（LOAD DATA/XML）：从服务器或客户端文件批量写入（仅 MySQL）；
/// - `CALL`：存储过程内部动作无法静态判定，按 fail-closed 处理；
/// - `SELECT ... INTO OUTFILE/DUMPFILE`：绕过导出功能直接写服务器磁盘（仅 MySQL）。
fn has_destructive_statement(sql: &str, driver: DriverKind) -> bool {
    const MYSQL_DESTRUCTIVE_KEYWORDS: &[&str] = &["TRUNCATE", "DROP", "LOAD", "CALL"];
    const PG_DESTRUCTIVE_KEYWORDS: &[&str] = &["TRUNCATE", "DROP", "CALL"];
    let keywords = match driver {
        DriverKind::MySql => MYSQL_DESTRUCTIVE_KEYWORDS,
        DriverKind::Postgres | DriverKind::Sqlite => PG_DESTRUCTIVE_KEYWORDS,
    };

    crate::sql::split_sql_statements(sql)
        .iter()
        .any(|statement| {
            let keyword = leading_keyword(statement);
            keywords.contains(&keyword.as_str())
                || (driver == DriverKind::MySql
                    && (contains_keyword(statement, "OUTFILE")
                        || contains_keyword(statement, "DUMPFILE")))
        })
}

/// 校验前端提交的定位条件（WHERE 片段），MySQL 方言入口。
pub fn validate_where_clause(table: &str, where_clause: &str) -> Result<()> {
    validate_where_clause_for(table, where_clause, DriverKind::MySql)
}

/// 按驱动方言校验前端提交的定位条件（WHERE 片段）。
///
/// 该片段会被拼进 `SELECT 1 FROM <table> WHERE <fragment>`，必须保证它只是一条
/// 普通 SELECT 的条件表达式：不接受多语句、UNION 等集合运算与 CTE，
/// 否则可借 `;` / `UNION SELECT` 改变语句结构。
pub fn validate_where_clause_for(
    table: &str,
    where_clause: &str,
    driver: DriverKind,
) -> Result<()> {
    if where_clause.trim().is_empty() {
        return Err(anyhow!("定位条件不能为空"));
    }
    let probe = format!("SELECT 1 FROM {} WHERE {}", table, where_clause);
    let statements =
        parse_statements(driver, &probe).map_err(|e| anyhow!("定位条件无法解析：{}", e))?;
    if statements.len() != 1 {
        return Err(anyhow!("定位条件只能是一条表达式"));
    }
    match &statements[0] {
        Statement::Query(query) => {
            if query.with.is_some() {
                return Err(anyhow!("定位条件不允许使用 CTE"));
            }
            match query.body.as_ref() {
                SetExpr::Select(_) => Ok(()),
                _ => Err(anyhow!("定位条件不允许包含 UNION 等集合运算")),
            }
        }
        _ => Err(anyhow!("定位条件无法解析")),
    }
}

fn check_statements(mode: SafetyMode, statements: &[Statement]) -> Result<()> {
    for statement in statements {
        match mode {
            SafetyMode::ReadOnly => {
                if !is_read_only(statement) {
                    return Err(anyhow!(READ_ONLY_MESSAGE));
                }
            }
            SafetyMode::Safe => {
                if is_safe_mode_blocked_statement(statement) {
                    return Err(anyhow!(SAFE_MODE_MESSAGE));
                }
            }
            SafetyMode::Off => {}
        }
    }
    Ok(())
}

/// 只读模式允许的语句：查询、元数据查询、会话/事务控制
fn is_read_only(statement: &Statement) -> bool {
    match statement {
        // CTE、集合运算和子查询都由 visitor 递归检查，不能只看 query.body。
        Statement::Query(query) => is_read_only_query(query),
        Statement::Explain {
            analyze,
            options,
            statement: explained,
            ..
        } => match explain_analyze_state(*analyze, options.as_deref()) {
            // 不带 ANALYZE 的 EXPLAIN 只生成计划，不执行内部语句，保持既有行为。
            Some(false) => true,
            Some(true) => is_read_only(explained),
            // 无法确认 EXPLAIN 是否会实际执行时按 fail-closed 处理。
            None => false,
        },
        Statement::ExplainTable { .. }
        | Statement::ShowFunctions { .. }
        | Statement::ShowVariable { .. }
        | Statement::ShowStatus { .. }
        | Statement::ShowVariables { .. }
        | Statement::ShowCreate { .. }
        | Statement::ShowColumns { .. }
        | Statement::ShowCatalogs { .. }
        | Statement::ShowDatabases { .. }
        | Statement::ShowProcessList { .. }
        | Statement::ShowSchemas { .. }
        | Statement::ShowCharset(_)
        | Statement::ShowObjects(_)
        | Statement::ShowTables { .. }
        | Statement::ShowViews { .. }
        | Statement::ShowCollation { .. }
        | Statement::Use(_)
        | Statement::Set(_)
        | Statement::StartTransaction { .. }
        | Statement::Commit { .. }
        | Statement::Rollback { .. }
        | Statement::Savepoint { .. }
        | Statement::ReleaseSavepoint { .. } => true,
        _ => false,
    }
}

fn is_read_only_query(query: &Query) -> bool {
    let mut visitor = QuerySafetyVisitor { read_only: true };
    matches!(query.visit(&mut visitor), ControlFlow::Continue(()))
}

/// 安全模式下需拦截的语句：不带 WHERE 的 UPDATE/DELETE、SELECT INTO 新表，
/// 以及会实际执行写语句的 EXPLAIN ANALYZE。
fn is_safe_mode_blocked_statement(statement: &Statement) -> bool {
    if let Statement::Explain {
        analyze,
        options,
        statement: explained,
        ..
    } = statement
    {
        return match explain_analyze_state(*analyze, options.as_deref()) {
            // 普通 EXPLAIN 不执行内部语句，保持原有放行行为。
            Some(false) => false,
            // EXPLAIN ANALYZE 会真正执行内部语句；Safe 模式同样不允许借它执行写操作。
            Some(true) => !is_read_only(explained),
            None => true,
        };
    }

    let mut visitor = QuerySafetyVisitor { read_only: false };
    matches!(statement.visit(&mut visitor), ControlFlow::Break(()))
}

/// 返回 EXPLAIN 是否启用 ANALYZE；`None` 表示选项无法静态确认，调用方应拒绝。
///
/// PostgreSQL 将 `EXPLAIN (ANALYZE ...)` 放在 `options` 中，而 MySQL 的
/// `EXPLAIN ANALYZE` 使用 `analyze` 标志。多个选项按最保守结果处理。
fn explain_analyze_state(analyze: bool, options: Option<&[UtilityOption]>) -> Option<bool> {
    let mut enabled = analyze;
    if let Some(options) = options {
        for option in options {
            if !option.name.value.eq_ignore_ascii_case("ANALYZE") {
                continue;
            }
            match explain_boolean_option(option.arg.as_ref()) {
                Some(true) => enabled = true,
                Some(false) => {}
                None => return None,
            }
        }
    }
    Some(enabled)
}

fn explain_boolean_option(expr: Option<&Expr>) -> Option<bool> {
    // `ANALYZE` 不带参数时默认开启；带参数但无法识别时由调用方拒绝。
    let Some(expr) = expr else {
        return Some(true);
    };
    match expr {
        Expr::Value(value) => match &value.value {
            Value::Boolean(value) => Some(*value),
            // PostgreSQL 的布尔选项也接受 1/0；无法识别的值一律视为未知。
            Value::Number(value, _) if value == "1" => Some(true),
            Value::Number(value, _) if value == "0" => Some(false),
            _ => None,
        },
        Expr::Identifier(ident) if ident.value.eq_ignore_ascii_case("TRUE") => Some(true),
        Expr::Identifier(ident) if ident.value.eq_ignore_ascii_case("ON") => Some(true),
        Expr::Identifier(ident) if ident.value.eq_ignore_ascii_case("FALSE") => Some(false),
        Expr::Identifier(ident) if ident.value.eq_ignore_ascii_case("OFF") => Some(false),
        _ => None,
    }
}

/// 遍历 Query/Statement 的所有子节点，避免漏掉 CTE、子查询和集合运算中的写操作。
struct QuerySafetyVisitor {
    /// true：只读模式，拒绝所有 DML 和任意 SELECT INTO；
    /// false：Safe 模式，仅拒绝无 WHERE 的 UPDATE/DELETE 和 INTO 新表。
    read_only: bool,
}

impl QuerySafetyVisitor {
    fn is_variable_into(expr: &Expr) -> bool {
        match expr {
            // sqlparser 的 MySQL 方言会把 `@name` 解析成裸标识符，其他路径可能
            // 解析成 Placeholder；加引号的 `@name` 是表名，不能当作变量。
            Expr::Identifier(ident) => {
                ident.quote_style.is_none()
                    && ident.value.starts_with('@')
                    && !ident.value.starts_with("@@")
            }
            Expr::Value(value) => match &value.value {
                Value::Placeholder(name) => name.starts_with('@') && !name.starts_with("@@"),
                _ => false,
            },
            _ => false,
        }
    }
}

impl Visitor for QuerySafetyVisitor {
    type Break = ();

    fn pre_visit_statement(&mut self, statement: &Statement) -> ControlFlow<Self::Break> {
        match statement {
            Statement::Update(update) => {
                if self.read_only || update.selection.is_none() {
                    return ControlFlow::Break(());
                }
            }
            Statement::Delete(delete) => {
                if self.read_only || delete.selection.is_none() {
                    return ControlFlow::Break(());
                }
            }
            // 这些节点若出现在查询/CTE 内部，本身就是写操作；只读模式一律拒绝。
            Statement::Insert(_) | Statement::Merge(_) if self.read_only => {
                return ControlFlow::Break(());
            }
            _ if self.read_only => return ControlFlow::Break(()),
            _ => {}
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<Self::Break> {
        let Some(into) = &select.into else {
            return ControlFlow::Continue(());
        };

        if self.read_only
            || into.targets.is_empty()
            || into
                .targets
                .iter()
                .any(|target| !Self::is_variable_into(target))
        {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }
}

/// 解析失败时的兜底判断：逐条按首关键字与 WHERE 关键字判断
fn check_by_keyword(mode: SafetyMode, sql: &str) -> Result<()> {
    for statement in crate::sql::split_sql_statements(sql) {
        let statement = statement.trim();
        if statement.is_empty() {
            continue;
        }

        let keyword = leading_keyword(statement);
        // EXPLAIN 解析失败时无法确认 ANALYZE 选项及内部语句；只要出现 ANALYZE
        // 就按可能实际执行处理，不能继续沿用普通 EXPLAIN 的放行规则。
        let explain_analyze = keyword == "EXPLAIN" && contains_keyword(statement, "ANALYZE");
        match mode {
            SafetyMode::ReadOnly => {
                if explain_analyze || !READ_ONLY_KEYWORDS.contains(&keyword.as_str()) {
                    return Err(anyhow!(READ_ONLY_MESSAGE));
                }
            }
            SafetyMode::Safe => {
                if explain_analyze {
                    return Err(anyhow!(SAFE_MODE_MESSAGE));
                }
                let is_write = keyword == "UPDATE" || keyword == "DELETE";
                if is_write && !contains_keyword(statement, "WHERE") {
                    return Err(anyhow!(SAFE_MODE_MESSAGE));
                }
                // WITH 开头时无法在兜底模式下判定 CTE 之后的真实动作，含写操作即拒绝
                if keyword == "WITH"
                    && (contains_keyword(statement, "UPDATE")
                        || contains_keyword(statement, "DELETE"))
                {
                    return Err(anyhow!(SAFE_MODE_MESSAGE));
                }
            }
            SafetyMode::Off => {}
        }
    }
    Ok(())
}

/// 取语句的首个关键字（跳过空白与注释），返回大写形式
fn leading_keyword(sql: &str) -> String {
    let mut word = String::new();
    let mut chars = sql.chars().peekable();

    while let Some(c) = chars.next() {
        if c.is_whitespace() {
            if word.is_empty() {
                continue;
            }
            break;
        }
        if c == '-' && chars.peek() == Some(&'-') {
            chars.next();
            for c in chars.by_ref() {
                if c == '\n' {
                    break;
                }
            }
        } else if c == '#' {
            for c in chars.by_ref() {
                if c == '\n' {
                    break;
                }
            }
        } else if c == '/' && chars.peek() == Some(&'*') {
            chars.next();
            let mut prev = '\0';
            for c in chars.by_ref() {
                if prev == '*' && c == '/' {
                    break;
                }
                prev = c;
            }
        } else if c.is_alphanumeric() || c == '_' {
            word.push(c);
        } else if !word.is_empty() {
            break;
        }
    }

    word.to_uppercase()
}

/// 判断语句中是否存在指定关键字（忽略字符串字面量、反引号标识符和注释中的内容）
fn contains_keyword(sql: &str, keyword: &str) -> bool {
    let mut word = String::new();
    let mut quote: Option<char> = None;
    let mut chars = sql.chars().peekable();

    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            if c == '\\' {
                chars.next();
            } else if c == q {
                if chars.peek() == Some(&q) {
                    chars.next();
                } else {
                    quote = None;
                }
            }
            continue;
        }

        match c {
            '\'' | '"' | '`' => {
                if word.eq_ignore_ascii_case(keyword) {
                    return true;
                }
                word.clear();
                quote = Some(c);
            }
            '-' if chars.peek() == Some(&'-') => {
                if word.eq_ignore_ascii_case(keyword) {
                    return true;
                }
                word.clear();
                chars.next();
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
            }
            '#' => {
                if word.eq_ignore_ascii_case(keyword) {
                    return true;
                }
                word.clear();
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                if word.eq_ignore_ascii_case(keyword) {
                    return true;
                }
                word.clear();
                chars.next();
                let mut prev = '\0';
                for c in chars.by_ref() {
                    if prev == '*' && c == '/' {
                        break;
                    }
                    prev = c;
                }
            }
            c if c.is_alphanumeric() || c == '_' || c == '$' => word.push(c),
            _ => {
                if word.eq_ignore_ascii_case(keyword) {
                    return true;
                }
                word.clear();
            }
        }
    }

    word.eq_ignore_ascii_case(keyword)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_single_statement_parses(driver: DriverKind, sql: &str) {
        let statements = parse_statements(driver, sql)
            .unwrap_or_else(|error| panic!("should parse {sql}: {error}"));
        assert_eq!(statements.len(), 1, "expected one statement: {sql}");
    }

    #[test]
    fn off_allows_everything() {
        assert!(enforce(SafetyMode::Off, "DELETE FROM t").is_ok());
        assert!(enforce(SafetyMode::Off, "DROP TABLE t").is_ok());
    }

    #[test]
    fn read_only_allows_queries() {
        for sql in [
            "SELECT * FROM t",
            "SELECT 1; SELECT 2",
            "SHOW TABLES",
            "SHOW VARIABLES LIKE 'x'",
            "DESC t",
            "EXPLAIN SELECT * FROM t",
            "USE demo",
            "SET NAMES utf8mb4",
            "BEGIN",
            "COMMIT",
            "WITH x AS (SELECT 1) SELECT * FROM x",
        ] {
            assert!(
                enforce(SafetyMode::ReadOnly, sql).is_ok(),
                "should allow: {sql}"
            );
        }
    }

    #[test]
    fn read_only_blocks_writes() {
        for sql in [
            "INSERT INTO t VALUES (1)",
            "UPDATE t SET a = 1 WHERE id = 1",
            "DELETE FROM t WHERE id = 1",
            "DROP TABLE t",
            "ALTER TABLE t ADD COLUMN c INT",
            "TRUNCATE TABLE t",
            "CALL p()",
            "CREATE TABLE t (id INT)",
        ] {
            let err = enforce(SafetyMode::ReadOnly, sql).unwrap_err().to_string();
            assert_eq!(err, READ_ONLY_MESSAGE, "should block: {sql}");
        }
    }

    #[test]
    fn read_only_blocks_any_unsafe_statement_in_batch() {
        assert!(enforce(SafetyMode::ReadOnly, "SELECT 1; DELETE FROM t").is_err());
    }

    #[test]
    fn read_only_blocks_replace() {
        assert!(enforce(SafetyMode::ReadOnly, "REPLACE INTO t VALUES (1)").is_err());
    }

    #[test]
    fn safe_blocks_write_without_where() {
        for sql in ["UPDATE t SET a = 1", "DELETE FROM t"] {
            let err = enforce(SafetyMode::Safe, sql).unwrap_err().to_string();
            assert_eq!(err, SAFE_MODE_MESSAGE, "should block: {sql}");
        }
    }

    #[test]
    fn safe_blocks_delete_without_where_in_batch() {
        let err = enforce(
            SafetyMode::Safe,
            "UPDATE t SET a = 1 WHERE id = 1; DELETE FROM t",
        )
        .unwrap_err()
        .to_string();
        assert_eq!(err, SAFE_MODE_MESSAGE);
    }

    #[test]
    fn safe_allows_write_with_where() {
        for sql in [
            "UPDATE t SET a = 1 WHERE id = 1",
            "DELETE FROM t WHERE id = 1",
            "INSERT INTO t VALUES (1)",
            "SELECT * FROM t",
        ] {
            assert!(
                enforce(SafetyMode::Safe, sql).is_ok(),
                "should allow: {sql}"
            );
        }
    }

    #[test]
    fn safe_blocks_destructive_statements() {
        for sql in [
            "TRUNCATE TABLE t",
            "DROP TABLE t",
            "DROP DATABASE demo",
            "LOAD DATA INFILE '/tmp/a.csv' INTO TABLE t",
            "CALL p()",
            "SELECT * FROM t INTO OUTFILE '/tmp/t.csv'",
            "SELECT 1; DROP TABLE t",
        ] {
            let err = enforce(SafetyMode::Safe, sql).unwrap_err().to_string();
            assert_eq!(err, SAFE_MODE_MESSAGE, "should block: {sql}");
        }
    }

    #[test]
    fn read_only_blocks_outfile_write() {
        let err = enforce(
            SafetyMode::ReadOnly,
            "SELECT * FROM t INTO OUTFILE '/tmp/t.csv'",
        )
        .unwrap_err()
        .to_string();
        assert_eq!(err, READ_ONLY_MESSAGE);
    }

    #[test]
    fn safe_keyword_fallback_ignores_where_in_literals() {
        // 值里出现 where 不能当成 WHERE 子句
        assert!(enforce(SafetyMode::Safe, "UPDATE t SET a = ' where '").is_err());
    }

    #[test]
    fn cte_prefixed_write_is_blocked() {
        // MySQL 支持 WITH 前缀 DELETE/UPDATE，sqlparser 会解析为 Query { body: Delete/Update }
        for sql in [
            "WITH c AS (SELECT 1) DELETE FROM t",
            "WITH c AS (SELECT 1) UPDATE t SET a = 1",
        ] {
            assert!(
                enforce(SafetyMode::ReadOnly, sql).is_err(),
                "read-only should block: {sql}"
            );
            assert!(
                enforce(SafetyMode::Safe, sql).is_err(),
                "safe should block: {sql}"
            );
        }
        // 带 WHERE 的 CTE 写操作在安全模式下放行，只读模式仍拦截
        let sql = "WITH c AS (SELECT 1) DELETE FROM t WHERE id = 1";
        assert!(enforce(SafetyMode::Safe, sql).is_ok());
        assert!(enforce(SafetyMode::ReadOnly, sql).is_err());
        // 纯 CTE 查询放行
        let sql = "WITH c AS (SELECT 1) SELECT * FROM c";
        assert!(enforce(SafetyMode::ReadOnly, sql).is_ok());
        assert!(enforce(SafetyMode::Safe, sql).is_ok());
    }

    #[test]
    fn postgres_cte_writes_are_checked_recursively() {
        for sql in [
            "WITH x AS (DELETE FROM t WHERE id = 1 RETURNING *) SELECT * FROM x",
            "WITH x AS (UPDATE t SET a = 1 WHERE id = 1 RETURNING *) SELECT * FROM x",
        ] {
            assert_single_statement_parses(DriverKind::Postgres, sql);
            assert_eq!(
                enforce_for(SafetyMode::ReadOnly, sql, DriverKind::Postgres)
                    .unwrap_err()
                    .to_string(),
                READ_ONLY_MESSAGE,
                "read-only should block: {sql}"
            );
            assert!(
                enforce_for(SafetyMode::Safe, sql, DriverKind::Postgres).is_ok(),
                "safe should allow constrained CTE write: {sql}"
            );
        }

        for sql in [
            "WITH x AS (DELETE FROM t RETURNING *) SELECT * FROM x",
            "WITH x AS (UPDATE t SET a = 1 RETURNING *) SELECT * FROM x",
            "WITH first_cte AS (SELECT 1), x AS (DELETE FROM t RETURNING *) SELECT * FROM x",
            "WITH x AS (WITH y AS (DELETE FROM t RETURNING *) SELECT * FROM y) SELECT * FROM x",
        ] {
            assert_single_statement_parses(DriverKind::Postgres, sql);
            assert!(
                enforce_for(SafetyMode::ReadOnly, sql, DriverKind::Postgres).is_err(),
                "read-only should block: {sql}"
            );
            assert_eq!(
                enforce_for(SafetyMode::Safe, sql, DriverKind::Postgres)
                    .unwrap_err()
                    .to_string(),
                SAFE_MODE_MESSAGE,
                "safe should block unconditional CTE write: {sql}"
            );
        }

        for sql in [
            "WITH x AS (INSERT INTO t (a) VALUES (1) RETURNING *) SELECT * FROM x",
            "WITH x AS (MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN DELETE RETURNING *) SELECT * FROM x",
        ] {
            assert_single_statement_parses(DriverKind::Postgres, sql);
            assert!(
                enforce_for(SafetyMode::ReadOnly, sql, DriverKind::Postgres).is_err(),
                "read-only should block: {sql}"
            );
            assert!(
                enforce_for(SafetyMode::Safe, sql, DriverKind::Postgres).is_ok(),
                "safe retains existing INSERT/MERGE semantics: {sql}"
            );
        }
    }

    #[test]
    fn select_into_table_is_blocked() {
        for sql in [
            "SELECT * INTO new_t FROM t",
            "SELECT * INTO TEMP TABLE new_t FROM t",
            "SELECT id INTO new_t FROM t UNION SELECT id FROM other_t",
        ] {
            assert_single_statement_parses(DriverKind::Postgres, sql);
            assert_eq!(
                enforce_for(SafetyMode::ReadOnly, sql, DriverKind::Postgres)
                    .unwrap_err()
                    .to_string(),
                READ_ONLY_MESSAGE,
                "read-only should block: {sql}"
            );
            assert_eq!(
                enforce_for(SafetyMode::Safe, sql, DriverKind::Postgres)
                    .unwrap_err()
                    .to_string(),
                SAFE_MODE_MESSAGE,
                "safe should block: {sql}"
            );
        }

        for driver in [DriverKind::MySql, DriverKind::Postgres, DriverKind::Sqlite] {
            assert!(enforce_for(SafetyMode::ReadOnly, "SELECT * FROM t", driver).is_ok());
            assert!(enforce_for(SafetyMode::Safe, "SELECT * FROM t", driver).is_ok());
        }
    }

    #[test]
    fn mysql_select_into_user_variables_is_not_a_table_write() {
        let sql = "SELECT id, name INTO @id, @name FROM t WHERE id = 1";
        assert_single_statement_parses(DriverKind::MySql, sql);
        assert!(enforce(SafetyMode::ReadOnly, sql).is_err());
        assert!(
            enforce(SafetyMode::Safe, sql).is_ok(),
            "variable SELECT INTO should not be treated as a new table"
        );
    }

    #[test]
    fn explain_analyze_writes_are_blocked() {
        for sql in [
            "EXPLAIN ANALYZE DELETE FROM t",
            "EXPLAIN ANALYZE DELETE FROM t WHERE id = 1",
            "EXPLAIN ANALYZE UPDATE t SET a = 1",
            "EXPLAIN ANALYZE INSERT INTO t (a) VALUES (1)",
            "EXPLAIN ANALYZE CREATE TABLE new_t AS SELECT * FROM t",
            "EXPLAIN (ANALYZE) DELETE FROM t WHERE id = 1",
            "EXPLAIN (ANALYZE TRUE) DELETE FROM t WHERE id = 1",
        ] {
            assert_single_statement_parses(DriverKind::Postgres, sql);
            assert_eq!(
                enforce_for(SafetyMode::ReadOnly, sql, DriverKind::Postgres)
                    .unwrap_err()
                    .to_string(),
                READ_ONLY_MESSAGE,
                "read-only should block: {sql}"
            );
            assert_eq!(
                enforce_for(SafetyMode::Safe, sql, DriverKind::Postgres)
                    .unwrap_err()
                    .to_string(),
                SAFE_MODE_MESSAGE,
                "safe should block: {sql}"
            );
        }

        for sql in [
            "EXPLAIN SELECT * FROM t",
            "EXPLAIN ANALYZE SELECT * FROM t",
            "EXPLAIN (ANALYZE TRUE) SELECT * FROM t",
        ] {
            assert_single_statement_parses(DriverKind::Postgres, sql);
            assert!(
                enforce_for(SafetyMode::ReadOnly, sql, DriverKind::Postgres).is_ok(),
                "read-only should allow: {sql}"
            );
            assert!(enforce_for(SafetyMode::Safe, sql, DriverKind::Postgres).is_ok());
        }

        // 显式关闭 ANALYZE 时不会执行内部 DELETE，可保持普通 EXPLAIN 的放行语义。
        let sql = "EXPLAIN (ANALYZE FALSE) DELETE FROM t";
        assert_single_statement_parses(DriverKind::Postgres, sql);
        assert!(enforce_for(SafetyMode::ReadOnly, sql, DriverKind::Postgres).is_ok());
        assert!(enforce_for(SafetyMode::Safe, sql, DriverKind::Postgres).is_ok());

        // 解析失败的 EXPLAIN ANALYZE 也不能退回普通 EXPLAIN 的放行逻辑。
        assert!(check_by_keyword(SafetyMode::ReadOnly, "EXPLAIN ANALYZE UNKNOWN WRITE").is_err());
        assert!(check_by_keyword(SafetyMode::Safe, "EXPLAIN ANALYZE UNKNOWN WRITE").is_err());
    }

    #[test]
    fn leading_keyword_skips_comments() {
        assert_eq!(leading_keyword("  -- note\n DELETE FROM t"), "DELETE");
        assert_eq!(leading_keyword("/* c */ update t set a = 1"), "UPDATE");
    }

    #[test]
    fn executable_comments_are_validated_like_statements() {
        // 服务端会执行 `/*!...*/` 里的内容，只读/安全模式必须同样拦截
        for sql in [
            "/*!50000 DROP TABLE t*/",
            "/*!50000 TRUNCATE TABLE t*/",
            "/*! DROP DATABASE demo */",
            "SELECT 1; /*!50000 DROP TABLE t*/",
        ] {
            let err = enforce(SafetyMode::ReadOnly, sql).unwrap_err().to_string();
            assert_eq!(err, READ_ONLY_MESSAGE, "read-only should block: {sql}");
        }

        for sql in [
            "/*!50000 TRUNCATE TABLE t*/",
            "/*!50000 DROP TABLE t*/",
            "/*!50000 DELETE FROM t*/",
        ] {
            let err = enforce(SafetyMode::Safe, sql).unwrap_err().to_string();
            assert_eq!(err, SAFE_MODE_MESSAGE, "safe should block: {sql}");
        }
    }

    #[test]
    fn executable_comments_allow_safe_statements() {
        for sql in [
            "/*!40101 SET NAMES utf8 */",
            "/*!40101 SET NAMES utf8 */; SELECT 1",
            "SELECT 1; /*!40101 SET NAMES utf8 */",
        ] {
            assert!(
                enforce(SafetyMode::ReadOnly, sql).is_ok(),
                "should allow: {sql}"
            );
            assert!(
                enforce(SafetyMode::Safe, sql).is_ok(),
                "should allow: {sql}"
            );
        }
    }

    #[test]
    fn executable_comment_markers_inside_literals_and_comments_are_ignored() {
        for sql in [
            "SELECT '/*! DROP TABLE t */'",
            "SELECT \"/*!50000 TRUNCATE TABLE t*/\"",
            "SELECT 1 -- /*! DROP TABLE t */",
            "/* 普通注释里的 /*! DROP TABLE t */ SELECT 1",
            "SELECT `/*! DROP TABLE t */` FROM t",
        ] {
            assert!(
                enforce(SafetyMode::ReadOnly, sql).is_ok(),
                "should allow: {sql}"
            );
            assert!(
                enforce(SafetyMode::Safe, sql).is_ok(),
                "should allow: {sql}"
            );
        }
    }

    #[test]
    fn postgres_read_only_allows_queries() {
        for sql in [
            "SELECT * FROM public.users",
            "SHOW search_path",
            "EXPLAIN SELECT * FROM t",
            "BEGIN",
            "COMMIT",
            "WITH x AS (SELECT 1) SELECT * FROM x",
        ] {
            assert!(
                enforce_for(SafetyMode::ReadOnly, sql, DriverKind::Postgres).is_ok(),
                "should allow: {sql}"
            );
        }
    }

    #[test]
    fn postgres_read_only_blocks_writes() {
        for sql in [
            "INSERT INTO t VALUES (1)",
            "UPDATE t SET a = 1 WHERE id = 1",
            "DELETE FROM t WHERE id = 1",
            "DROP TABLE t",
            "ALTER TABLE t ADD COLUMN c INT",
            "TRUNCATE TABLE t",
            "CALL p()",
            "CREATE TABLE t (id INT)",
        ] {
            let err = enforce_for(SafetyMode::ReadOnly, sql, DriverKind::Postgres)
                .unwrap_err()
                .to_string();
            assert_eq!(err, READ_ONLY_MESSAGE, "should block: {sql}");
        }
    }

    #[test]
    fn postgres_safe_mode_blocks_unconditional_writes() {
        for sql in ["UPDATE t SET a = 1", "DELETE FROM t"] {
            let err = enforce_for(SafetyMode::Safe, sql, DriverKind::Postgres)
                .unwrap_err()
                .to_string();
            assert_eq!(err, SAFE_MODE_MESSAGE, "should block: {sql}");
        }
        for sql in [
            "UPDATE t SET a = 1 WHERE id = 1",
            "DELETE FROM t WHERE id = 1",
            "SELECT * FROM t",
        ] {
            assert!(
                enforce_for(SafetyMode::Safe, sql, DriverKind::Postgres).is_ok(),
                "should allow: {sql}"
            );
        }
    }

    #[test]
    fn postgres_where_clause_accepts_double_quoted_identifiers() {
        // PG 的标识符用双引号；MySQL 方言会把双引号当字符串，必须按驱动选方言
        assert!(validate_where_clause_for(
            "\"crm\".\"orders\"",
            "\"id\" = 1",
            DriverKind::Postgres
        )
        .is_ok());
        assert!(validate_where_clause_for("`orders`", "id = 1", DriverKind::MySql).is_ok());
    }

    #[test]
    fn postgres_where_clause_rejects_multi_statement_injection() {
        for clause in ["1 = 1; DROP TABLE t", "1 = 1 UNION SELECT 1"] {
            assert!(
                validate_where_clause_for("\"orders\"", clause, DriverKind::Postgres).is_err(),
                "should reject: {clause}"
            );
        }
    }

    #[test]
    fn postgres_does_not_treat_mysql_executable_comments_as_statements() {
        // `/*! ... */` 在 PG 里只是普通注释，不能误判为可执行语句而拦住合法查询
        let sql = "SELECT 1 /*!50000 DROP TABLE t*/";
        assert!(enforce_for(SafetyMode::ReadOnly, sql, DriverKind::Postgres).is_ok());
    }
}
