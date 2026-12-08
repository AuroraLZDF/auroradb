import type { Page } from '@playwright/test'

/**
 * E2E 用的 Tauri IPC 假实现。
 *
 * 真实应用里所有数据都来自 Tauri 后端（`invoke`），浏览器里没有 Rust 侧实现。
 * 这里在页面加载前注入一个最小可用的 `window.__TAURI_INTERNALS__`，
 * 让前端代码无需任何改动就能跑在 Vite dev server 上：
 * - 后端命令按「内存表 + fixture 列定义」返回固定数据；
 * - `apply_table_changes` 会把 UPDATE 语句回写到内存行，保证保存后重新加载能看到新值；
 * - `window.__e2e.simulateUnchanged = true` 可注入 H-13 异常：apply_table_changes 跳过写库并上报 unchanged；
 * - 所有调用都记录在 `window.__e2e.calls`，供用例断言「哪个命令被调用了」。
 */

export interface MockColumn {
  name: string
  data_type: string
  is_primary?: boolean
  is_auto_increment?: boolean
  is_nullable?: boolean
}

export interface MockFixture {
  connectionName: string
  host: string
  port: number
  username: string
  password: string
  database: string
  table: string
  columns: MockColumn[]
  rows: unknown[][]
  /** 对象树中额外的数据库（仅出现在列表层，表共用 fixture 数据），用于多库选择场景 */
  extraDatabases?: string[]
}

export interface InvokeCall {
  cmd: string
  args: Record<string, unknown>
}

/** 默认数据集：一个 `shop.users` 表，两行数据，`id` 为主键（可编辑的前置条件） */
export const FIXTURE: MockFixture = {
  connectionName: 'E2E 本地库',
  host: '127.0.0.1',
  port: 3306,
  username: 'root',
  password: 'secret',
  database: 'shop',
  table: 'users',
  columns: [
    { name: 'id', data_type: 'int', is_primary: true, is_auto_increment: true },
    { name: 'name', data_type: 'varchar' },
    { name: 'email', data_type: 'varchar' },
  ],
  rows: [
    [1, 'Alice', 'alice@example.com'],
    [2, 'Bob', 'bob@example.com'],
  ],
}

/** 在每个页面加载前注入 Tauri mock，必须在 `page.goto` 之前调用 */
export async function installTauriMock(page: Page, fixture: MockFixture = FIXTURE): Promise<void> {
  await page.addInitScript((data: MockFixture) => {
    interface TableState {
      columns: typeof columns
      rows: unknown[][]
    }

    interface MockState {
      calls: InvokeCall[]
      rows: unknown[][]
      tables: Record<string, TableState>
      connectionId: string
      database: string
      connected: boolean
      /** H-13 异常注入开关：为 true 时 apply_table_changes 跳过写库并上报 unchanged */
      simulateUnchanged: boolean
      /** 执行失败注入开关：为 true 时 execute_sql 抛出 MySQL 语法错误，验证失败后的恢复路径 */
      simulateSqlError: boolean
    }

    type Args = Record<string, unknown>

    const state: MockState = {
      calls: [],
      rows: data.rows.map((row) => row.slice()),
      tables: {},
      connectionId: '',
      database: data.database,
      connected: false,
      simulateUnchanged: false,
      simulateSqlError: false,
    }

    const columns = data.columns.map((column) => ({
      name: column.name,
      data_type: column.data_type,
      is_nullable: column.is_nullable !== false,
      is_primary: column.is_primary === true,
      is_auto_increment: column.is_auto_increment === true,
    }))

    function connectionStatus() {
      return {
        id: state.connectionId || 'conn_e2e',
        name: data.connectionName,
        driver: 'mysql',
        database: state.database,
        host: data.host,
        port: data.port,
        username: data.username,
        state: state.connected ? 'connected' : 'disconnected',
        message: state.connected ? '连接成功' : '未连接',
        connected_at: state.connected ? new Date().toISOString() : undefined,
        stability_score: 100,
        health_status: 'good',
        // 非只读模式，且驱动不是 postgres，表格才允许编辑
        safety_mode: 'off',
      }
    }

    // ---- 极简 SQL 解析：够用即可，只处理前端生成的 UPDATE ... SET ... WHERE ... ----

    function stripIdentifier(raw: string): string {
      return raw.replace(/^`|`$/g, '')
    }

    function columnIndex(name: string): number {
      return columns.findIndex((column) => column.name === name)
    }

    function cellText(value: unknown): string {
      return value === null || value === undefined ? 'NULL' : String(value)
    }

    function unescapeSqlString(literal: string): string {
      return literal.slice(1, -1).replaceAll("''", "'").replaceAll('\\\\', '\\')
    }

    /** 从 `start` 位置读一个 SQL 字面量，返回值与下一个扫描位置 */
    function readLiteral(text: string, start: number): { value: unknown; next: number } {
      let index = start
      while (index < text.length && /\s/.test(text[index] ?? '')) index += 1
      const rest = text.slice(index)
      const quoted = /^'(?:[^'\\]|\\.|'')*'/.exec(rest)
      if (quoted) {
        return { value: unescapeSqlString(quoted[0]), next: index + quoted[0].length }
      }
      const bare = /^(NULL|-?\d+(?:\.\d+)?)/i.exec(rest)
      if (bare) {
        return {
          value: /^NULL$/i.test(bare[0]) ? null : Number(bare[0]),
          next: index + bare[0].length,
        }
      }
      return { value: rest.trim(), next: text.length }
    }

    /** 按分隔符切分，但跳过引号内的内容（值里可能包含逗号或 AND） */
    function splitTopLevel(text: string, separator: RegExp): string[] {
      const parts: string[] = []
      let current = ''
      let index = 0
      while (index < text.length) {
        const char = text[index]
        if (char === "'") {
          const literal = /^'(?:[^'\\]|\\.|'')*'/.exec(text.slice(index))
          if (literal) {
            current += literal[0]
            index += literal[0].length
            continue
          }
        }
        const match = separator.exec(text.slice(index))
        if (match && match.index === 0) {
          parts.push(current)
          current = ''
          index += match[0].length
          continue
        }
        current += char
        index += 1
      }
      parts.push(current)
      return parts.map((part) => part.trim()).filter((part) => part.length > 0)
    }

    function parseAssignments(text: string): Array<{ name: string; value: unknown }> {
      return splitTopLevel(text, /^,\s*/).flatMap((segment) => {
        const match = /^(`[^`]+`|[\w$]+)\s*=\s*/.exec(segment)
        if (!match) return []
        return [{ name: stripIdentifier(match[1]), value: readLiteral(segment, match[0].length).value }]
      })
    }

    function parseConditions(text: string): Array<{ name: string; value: unknown; isNull: boolean }> {
      return splitTopLevel(text, /^\s+AND\s+/i).flatMap((segment) => {
        const nullMatch = /^(`[^`]+`|[\w$]+)\s+IS\s+(NOT\s+)?NULL$/i.exec(segment)
        if (nullMatch) {
          return [{ name: stripIdentifier(nullMatch[1]), value: null, isNull: !nullMatch[2] }]
        }
        const match = /^(`[^`]+`|[\w$]+)\s*=\s*/.exec(segment)
        if (!match) return []
        return [
          {
            name: stripIdentifier(match[1]),
            value: readLiteral(segment, match[0].length).value,
            isNull: false,
          },
        ]
      })
    }

    /** 把 UPDATE 语句应用到内存行，模拟后端写库 */
    function applyUpdate(sql: string): void {
      const match = /^\s*UPDATE\s+(?:`[^`]+`|[\w$]+)\s+SET\s+([\s\S]+?)\s+WHERE\s+([\s\S]+?)\s*;?\s*$/i.exec(sql)
      if (!match) return
      const assignments = parseAssignments(match[1] ?? '')
      const conditions = parseConditions(match[2] ?? '')
      if (assignments.length === 0) return

      for (const row of state.rows) {
        const matched = conditions.every((condition) => {
          const index = columnIndex(condition.name)
          if (index < 0) return false
          if (condition.isNull) return row[index] === null || row[index] === undefined
          return cellText(row[index]) === cellText(condition.value)
        })
        if (!matched) continue
        for (const assignment of assignments) {
          const index = columnIndex(assignment.name)
          if (index >= 0) row[index] = assignment.value
        }
      }
    }

    // ---- 命令路由 ----

    function databaseTree() {
      const extras = (data.extraDatabases ?? []).map((name, index) => ({
        id: `db_extra_${index}`,
        name,
        object_type: 'Database' as const,
      }))
      return [{ id: `db_${data.database}`, name: state.database, object_type: 'Database' }, ...extras]
    }

    function tableTree() {
      return [
        { id: `tbl_${data.table}`, name: data.table, object_type: 'Table' },
        { id: 'tbl_orders', name: 'orders', object_type: 'Table' },
        { id: 'tbl_products', name: 'products', object_type: 'Table' },
      ]
    }

    /** 过滤条件语义与 Rust 侧保持一致：Like = 包含匹配（无通配符时自动补 %）。 */
    function matchesFilter(row: unknown[], filter: DataFilterCondition): boolean {
      const index = columnIndex(filter.column)
      if (index < 0) return false
      const cell = row[index]
      const text = cellText(cell)
      const value = filter.value === null || filter.value === undefined ? '' : String(filter.value)
      switch (filter.operator) {
        case 'Eq': return text === value
        case 'Ne': return text !== value
        case 'Gt': return Number(text) > Number(value)
        case 'Gte': return Number(text) >= Number(value)
        case 'Lt': return Number(text) < Number(value)
        case 'Lte': return Number(text) <= Number(value)
        case 'Like': {
          const pattern = value.includes('%') || value.includes('_')
            ? value
            : `%${value}%`
          const escaped = pattern.replace(/[.*+?^${}()|[\]\\]/g, '\\$&').replace(/%/g, '.*').replace(/_/g, '.')
          return new RegExp(`^${escaped}$`, 'i').test(text)
        }
        case 'IsNull': return cell === null || cell === undefined
        case 'IsNotNull': return cell !== null && cell !== undefined
        default: return true
      }
    }

    type DataFilterCondition = {
      column: string
      operator: string
      value?: unknown
    }

    function queryTableData(args: Args) {
      const request = (args.request ?? {}) as {
        table?: string
        page?: number
        page_size?: number
        search?: string
        filters?: DataFilterCondition[]
        filter_logic?: string
      }
      const table = request.table || data.table
      const tableState = state.tables[table]
      const tableColumns = tableState?.columns ?? columns
      const tableRows = tableState?.rows ?? state.rows
      const page = request.page ?? 1
      const pageSize = request.page_size ?? 100
      const keyword = (request.search ?? '').trim().toLowerCase()
      const filters = request.filters ?? []
      const isOr = (request.filter_logic ?? 'and').toLowerCase() === 'or'
      const matchedFilters = (row: unknown[]) =>
        filters.length === 0
          ? true
          : isOr
            ? filters.some((filter) => matchesFilter(row, filter))
            : filters.every((filter) => matchesFilter(row, filter))
      const rows = tableRows.filter(
        (row) =>
          matchedFilters(row) &&
          (!keyword || row.some((cell) => cellText(cell).toLowerCase().includes(keyword))),
      )
      const start = (page - 1) * pageSize
      return {
        columns: tableColumns,
        // 逐行浅拷贝：真实 IPC 会传回全新数组，前端对单元格的本地修改
        // 不得污染 mock 的「后端」状态（否则 H-13 的 unchanged 场景无法观察）
        rows: rows.slice(start, start + pageSize).map((row) => row.slice()),
        total_count: rows.length,
        page,
        page_size: pageSize,
        execution_time_ms: 1,
      }
    }

    function tableStructure(args: Args) {
      const table = String(args.table || data.table)
      const tableColumns = state.tables[table]?.columns ?? columns
      return {
        table_name: table,
        engine: 'InnoDB',
        charset: 'utf8mb4',
        collation: 'utf8mb4_general_ci',
        row_count: state.rows.length,
        data_size: 16384,
        index_size: 0,
        create_time: '2026-01-01 00:00:00',
        update_time: '2026-01-01 00:00:00',
        create_statement: `CREATE TABLE \`${data.table}\` (id INT PRIMARY KEY)`,
        columns: tableColumns.map((column) => ({
          name: column.name,
          data_type: column.data_type,
          is_nullable: column.is_nullable,
          is_primary: column.is_primary,
          is_auto_increment: column.is_auto_increment,
          default_value: null,
          comment: '',
        })),
        indexes: [
          {
            name: 'PRIMARY',
            index_type: 'BTREE',
            columns: ['id'],
            is_unique: true,
          },
        ],
        foreign_keys: [],
      }
    }

    function databaseInfo() {
      return {
        database: state.database,
        charset: 'utf8mb4',
        collation: 'utf8mb4_general_ci',
        table_count: 1,
        data_size: 16384,
        index_size: 0,
        total_size: 16384,
        create_time: '2026-01-01 00:00:00',
      }
    }

    function executeSql(args: Args) {
      // 执行失败注入：模拟真实 MySQL 语法错误（含换行 near 片段与 "at line N"，
      // N 可超过文档行数，触发错误行定位/高亮链路）
      if (state.simulateSqlError) {
        throw new Error(
          "数据库错误（4200）：You have an error in your SQL syntax; check the manual that corresponds to your MySQL server version for the right syntax to use near 'VALUES\n" +
            "  (68322, 21092),\n" +
            "  (50750, 66403),\n" +
            "  (5382, 70144),\n" +
            "  (46953, 98022),\n" +
            "' at line 13",
        )
      }
      const sql = String(args.sql ?? '')
      // 只读语句返回整表结果集，其余语句按「影响 1 行」处理
      if (/^\s*(select|show|desc|describe|explain)\b/i.test(sql)) {
        return {
          columns,
          rows: state.rows.map((row) => row.slice()),
          execution_time_ms: 1,
          rows_returned: state.rows.length,
        }
      }
      return {
        columns: [],
        rows: [],
        execution_time_ms: 1,
        rows_affected: 1,
        rows_returned: 0,
      }
    }

    function applyTableChanges(args: Args) {
      const changes = (args.changes ?? []) as Array<{ kind?: string; sql?: string }>
      // H-13 注入开关：模拟「UPDATE/DELETE 影响 0 行」（记录可能已被他人变更或不存在），
      // 跳过写库并按真实后端语义上报 unchanged（applied 仍为语句总数）。
      // 每个用例都有独立页面与独立 state，无需跨用例清理；用例内自行复位。
      if (state.simulateUnchanged) {
        return {
          applied: changes.length,
          unchanged: changes.filter((change) => change.kind !== 'insert').length,
        }
      }
      // orders 用独立行集；users 继续走默认 state.rows。
      const orders = state.tables.orders
      for (const change of changes) {
        if (change.kind === 'update' && change.sql) {
          if (/`?orders`?/i.test(change.sql) && orders) {
            const target = state.rows
            state.rows = orders.rows
            try { applyUpdate(change.sql) } finally { state.rows = target }
          } else {
            applyUpdate(change.sql)
          }
        }
      }
      return { applied: changes.length, unchanged: 0 }
    }

    function handleCommand(cmd: string, args: Args): unknown {
      switch (cmd) {
        case 'get_license_status':
          return { activated: false, edition: 'free', fingerprint: 'e2e', features: [] }
        case 'connect': {
          const config = (args.config ?? {}) as { id?: string; database?: string }
          state.connectionId = config.id ?? 'conn_e2e'
          state.database = config.database || data.database
          state.connected = true
          state.tables.orders = {
            columns: [
              { name: 'id', data_type: 'int', is_nullable: false, is_primary: true, is_auto_increment: true },
              { name: 'amount', data_type: 'int', is_nullable: true, is_primary: false, is_auto_increment: false },
            ],
            rows: [[10, 100]],
          }
          // 第三张表：供「多标签批量关闭 → 相邻 Tab 自动激活」场景使用
          state.tables.products = {
            columns: [
              { name: 'id', data_type: 'int', is_nullable: false, is_primary: true, is_auto_increment: true },
              { name: 'name', data_type: 'varchar', is_nullable: true, is_primary: false, is_auto_increment: false },
            ],
            rows: [[1, 'P1'], [2, 'P2']],
          }
          return connectionStatus()
        }
        case 'disconnect':
          state.connected = false
          return null
        case 'get_connection_status':
          return connectionStatus()
        case 'get_object_tree':
          return args.database ? tableTree() : databaseTree()
        case 'query_table_data':
          return queryTableData(args)
        case 'get_table_structure':
          return tableStructure(args)
        case 'get_referencing_foreign_keys':
          // 单元格右键菜单会拉取「指向其它表的外键」；fixture 无外键，返回空数组
          // （不能返回 null：前端直接对结果取 .length）
          return []
        case 'get_database_info':
          return databaseInfo()
        case 'get_schema_snapshot':
          return {
            database: state.database,
            tables: [
              {
                name: data.table,
                object_type: 'Table',
                columns: columns.map((column) => ({ name: column.name, data_type: column.data_type })),
              },
            ],
          }
        case 'split_sql_statements':
          return [args.sql]
        case 'execute_sql':
          return executeSql(args)
        case 'apply_table_changes':
          return applyTableChanges(args)
        case 'export_table_to_file':
        case 'export_table_to_excel':
          return `/tmp/auroradb-e2e/${String(args.filename ?? 'export.csv')}`
        case 'import_data':
          return 0
        case 'save_connection_password':
        case 'get_connection_password':
        case 'find_connection_password':
        case 'delete_connection_password':
        case 'begin_transaction':
        case 'commit_transaction':
        case 'rollback_transaction':
        case 'plugin:event|unlisten':
          return null
        case 'cancel_query':
          return false
        case 'take_pending_sql_files':
          return []
        case 'plugin:event|listen':
          return 1
        default:
          // 未覆盖的命令返回 null：前端大多会 await 后忽略结果
          return null
      }
    }

    // ---- 注入最小可用的 Tauri 运行时 ----

    const callbacks = new Map<number, unknown>()
    let nextCallbackId = 1

    const tauriWindow = window as unknown as {
      __TAURI_INTERNALS__: Record<string, unknown>
      __e2e: MockState
    }

    tauriWindow.__e2e = state
    tauriWindow.__TAURI_INTERNALS__ = {
      invoke: (cmd: string, args?: Args) => {
        state.calls.push({ cmd, args: args ?? {} })
        // 命令处理器抛错时转为 Promise 拒绝，与真实 Tauri invoke 的失败语义一致
        try {
          return Promise.resolve(handleCommand(cmd, args ?? {}))
        } catch (e) {
          return Promise.reject(e instanceof Error ? e.message : String(e))
        }
      },
      transformCallback: (callback?: unknown) => {
        const id = nextCallbackId
        nextCallbackId += 1
        callbacks.set(id, callback)
        return id
      },
      unregisterCallback: (id: number) => {
        callbacks.delete(id)
      },
      convertFileSrc: (path: string) => path,
      metadata: {
        currentWindow: { label: 'main' },
        currentWebview: { label: 'main', windowLabel: 'main' },
      },
    }
  }, fixture)
}

/** 读取页面内已记录的 Tauri 命令调用（按调用顺序） */
export async function getTauriCalls(page: Page): Promise<InvokeCall[]> {
  return page.evaluate(() => {
    const state = (window as unknown as { __e2e?: { calls: InvokeCall[] } }).__e2e
    return state ? JSON.parse(JSON.stringify(state.calls)) : []
  })
}
