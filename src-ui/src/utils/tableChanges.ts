import { quoteIdentifier, quoteQualifiedIdentifier } from './sql'
import type { DriverKind } from '@/stores/savedConnections'
import type { TableChange } from '@/stores/dataBrowser'

/** 生成 WHERE 子句与 SQL 字面量只需要列名、主键标记与列类型 */
interface ColumnMeta {
  name: string
  is_primary: boolean
  /** 列类型：二进制列的值是 Base64 文本，需还原成字节字面量 */
  data_type?: string
}

/** 单元格编辑：oldRowData 为修改前的整行，用于定位被修改的行 */
interface CellEdit {
  /** 稳定行身份；兼容数字行号，同一原始行的多个单元格必须使用相同身份 */
  rowIndex: number | string
  colIndex: number
  oldRowData?: unknown[] | null
  newValue: unknown
}

interface SqlValueOptions {
  driver?: DriverKind
  data_type?: string
}

const BINARY_TYPE_KEYWORDS = ['binary', 'blob', 'bytea']

/** 是否为二进制列（后端把这些列编码成 Base64 字符串返回） */
export function isBinaryType(dataType?: string): boolean {
  if (!dataType) return false
  const lower = dataType.toLowerCase()
  return BINARY_TYPE_KEYWORDS.some(keyword => lower.includes(keyword))
}

const TEXTUAL_TYPE_KEYWORDS = ['char', 'text', 'enum', 'set']

/**
 * 是否为文本列。只有文本列的「清空输入框」按空字符串 '' 保存；
 * 二进制 / 日期时间 / 数值等列维持「清空即 NULL」的既有语义，
 * 避免 SET col = '' 写入非法值（如 JSON 校验失败、严格模式整数报错）。
 */
export function isTextualType(dataType?: string): boolean {
  if (!dataType) return false
  const lower = dataType.toLowerCase()
  return TEXTUAL_TYPE_KEYWORDS.some(keyword => lower.includes(keyword))
}

/**
 * 把行内编辑输入还原为单元格值，区分「空文本」与「NULL」（H-09）：
 * - 有输入 → 原样作为文本；
 * - 空输入且原值就是 NULL → 保持 NULL（未输入视为未修改，不产生 UPDATE）；
 * - 空输入的非文本列（二进制 / 日期时间 / 数值等）→ NULL，维持既有行为；
 * - 空输入的文本列 → 空字符串 ''，显式置 NULL 走右键菜单「设为 NULL」。
 */
export function resolveEditedValue(originalValue: unknown, inputValue: string, dataType?: string): unknown {
  if (inputValue !== '') return inputValue
  if (originalValue === null || originalValue === undefined) return null
  if (!isTextualType(dataType)) return null
  return ''
}

function formatStringLiteral(value: string, driver: DriverKind): string {
  if (driver === 'postgres') {
    // PG 默认 standard_conforming_strings=on：反斜杠不是转义符，只需翻倍单引号
    // NUL 字符无法出现在 PG 文本中，写入前直接丢弃（不用正则，避免 lint 的控制字符告警）
    return `'${value.replaceAll('\u0000', '').replace(/'/g, "''")}'`
  }
  return `'${value.replace(/\\/g, '\\\\').replace(/'/g, "''")}'`
}

/** Base64 文本还原为字节字面量，避免把 Base64 文本本身写回二进制列 */
function formatBinaryLiteral(base64: string, driver: DriverKind): string {
  const escaped = base64.replace(/\\/g, '\\\\').replace(/'/g, "''")
  if (driver === 'postgres') {
    return `decode('${escaped}', 'base64')`
  }
  return `FROM_BASE64('${escaped}')`
}

/**
 * 将 JS 值转换为 SQL 字面量。
 * MySQL 单引号按 SQL 标准翻倍为 ''，而不是 \'（H-11）：会话开启 NO_BACKSLASH_ESCAPES
 * 时反斜杠不再是转义字符，\' 会被解析成「字面反斜杠 + 提前终止的引号」，含单引号的
 * UPDATE/INSERT 直接失败；'' 在默认模式与 NO_BACKSLASH_ESCAPES 模式下都表示字面单引号，
 * 两种模式通用。前端拿不到会话 sql_mode（连接属性/IPC 均无该信息），因此保留反斜杠
 * 转义以保默认模式正确（不转义会把 `a\b` 之类值写错）；若会话恰好开启了
 * NO_BACKSLASH_ESCAPES，含反斜杠的值会多一层字面反斜杠——不破坏语句结构、不产生注入，
 * 仅该类值不逐字节保真。PG 只翻倍单引号。二进制列的值是 Base64，需按方言还原为字节字面量。
 */
export function formatSqlValue(value: unknown, options: SqlValueOptions = {}): string {
  const driver = options.driver ?? 'mysql'
  if (value === null || value === undefined) return 'NULL'
  if (typeof value === 'string') {
    if (isBinaryType(options.data_type)) return formatBinaryLiteral(value, driver)
    return formatStringLiteral(value, driver)
  }
  if (typeof value === 'boolean') return value ? '1' : '0'
  return String(value)
}

function formatComparison(
  column: ColumnMeta,
  value: unknown,
  driver: DriverKind
): string {
  const quoted = quoteIdentifier(column.name, driver)
  if (value === null || value === undefined) return `${quoted} IS NULL`
  return `${quoted} = ${formatSqlValue(value, { driver, data_type: column.data_type })}`
}

/** 值判等：行数据可能是数字/布尔，输入框给的是字符串，按字符串归一化比较 */
export function isSameValue(a: unknown, b: unknown): boolean {
  if (a === b) return true
  if (a === null || a === undefined || b === null || b === undefined) return false
  return String(a) === String(b)
}

/**
 * 构建 WHERE 子句（用于 UPDATE 和 DELETE）。
 * 只用主键定位：无主键时返回空串，调用方据此禁止编辑。
 */
export function buildWhereClause(
  columns: ColumnMeta[],
  rowData: unknown[],
  driver: DriverKind = 'mysql'
): string {
  const primaryKeys = columns.filter(col => col.is_primary)
  if (primaryKeys.length === 0) return ''

  return primaryKeys
    .map(pk => {
      const colIndex = columns.findIndex(c => c.name === pk.name)
      const pkValue = colIndex >= 0 ? rowData[colIndex] : undefined
      return formatComparison(pk, pkValue, driver)
    })
    .join(' AND ')
}

/**
 * 汇总待提交的表数据变更，SQL 由前端生成、后端在同一事务中执行。
 * - 同一行的多个单元格编辑合并为一条 UPDATE
 * - 无主键的行无法定位，跳过其 UPDATE / DELETE
 */
export function collectTableChanges(params: {
  table: string
  columns: ColumnMeta[]
  edits: Iterable<CellEdit>
  inserts: unknown[][]
  deletes: unknown[][]
  driver?: DriverKind
}): TableChange[] {
  const { table, columns, edits, inserts, deletes } = params
  const driver = params.driver ?? 'mysql'
  const changes: TableChange[] = []

  const rowUpdates = new Map<number | string, { oldRow: unknown[]; values: Map<number, unknown> }>()
  for (const cell of edits) {
    if (!cell.oldRowData) continue
    let entry = rowUpdates.get(cell.rowIndex)
    if (!entry) {
      entry = { oldRow: cell.oldRowData, values: new Map() }
      rowUpdates.set(cell.rowIndex, entry)
    }
    entry.values.set(cell.colIndex, cell.newValue)
  }
  for (const entry of rowUpdates.values()) {
    const whereClause = buildWhereClause(columns, entry.oldRow, driver)
    if (!whereClause) continue
    const assignments = Array.from(entry.values.entries())
      .filter(([colIndex, value]) => {
        const column = columns[colIndex]
        if (!column) return false
        // 与原始行等值的改动不写入 SET，避免产生 `SET col = 原值` 的空更新
        return !isSameValue(entry.oldRow[colIndex], value)
      })
      .map(([colIndex, value]) => {
        const column = columns[colIndex]!
        const literal = formatSqlValue(value, { driver, data_type: column.data_type })
        return `${quoteIdentifier(column.name, driver)} = ${literal}`
      })
      .join(', ')
    if (!assignments) continue
    changes.push({
      kind: 'update',
      sql: `UPDATE ${quoteQualifiedIdentifier(table, driver)} SET ${assignments} WHERE ${whereClause}`,
      table,
      where_clause: whereClause
    })
  }

  const columnList = columns.map(c => quoteIdentifier(c.name, driver)).join(', ')
  for (const row of inserts) {
    const values = row
      .map((value, index) =>
        formatSqlValue(value, { driver, data_type: columns[index]?.data_type })
      )
      .join(', ')
    changes.push({
      kind: 'insert',
      sql: `INSERT INTO ${quoteQualifiedIdentifier(table, driver)} (${columnList}) VALUES (${values})`,
      table
    })
  }

  for (const rowData of deletes) {
    const whereClause = buildWhereClause(columns, rowData, driver)
    if (!whereClause) continue
    changes.push({
      kind: 'delete',
      sql: `DELETE FROM ${quoteQualifiedIdentifier(table, driver)} WHERE ${whereClause}`,
      table,
      where_clause: whereClause
    })
  }

  return changes
}

/** 后端 apply_table_changes 的返回结构：applied 为语句总数，unchanged 为影响 0 行的 UPDATE/DELETE 数 */
export interface ApplyChangesReport {
  applied: number
  unchanged: number
}

/** 保存结果汇总：区分实际生效与未生效（影响 0 行）的语句数 */
export interface ApplyChangesSummary {
  /** 提交的语句总数 */
  total: number
  /** 实际生效的语句数 */
  effective: number
  /** 影响 0 行而未生效的语句数（记录可能已被他人变更或不存在） */
  skipped: number
}

/**
 * 汇总保存结果（H-13）：UPDATE / DELETE 按主键定位，影响 0 行说明记录已被他人
 * 变更或不存在，必须向用户显式提示而不是静默成功。行已不存在时后端会直接报错
 * 回滚，unchanged 只统计 0 行命中但行仍在的情况；这里对返回值做防御性钳制，
 * 保证不产生负数，也不会把 INSERT 误计入未生效。
 */
export function summarizeApplyResult(
  changes: TableChange[],
  report: ApplyChangesReport
): ApplyChangesSummary {
  const total = changes.length
  const mutableCount = changes.filter(change => change.kind !== 'insert').length
  const skipped = Math.min(Math.max(report.unchanged, 0), mutableCount)
  return {
    total,
    effective: Math.max(total - skipped, 0),
    skipped
  }
}
