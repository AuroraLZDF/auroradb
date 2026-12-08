/** SQL Tab / 历史重跑的目标解析。目标缺失时禁止自动执行，避免落到全局当前库。 */
export interface SqlExecutionTarget {
  connectionId: string
  /** undefined 表示普通新 Tab 未指定，可回退连接默认库；空字符串表示明确缺失，不得自动执行 */
  database?: string
}

export function canAutoRunSql(target: Partial<SqlExecutionTarget> | null | undefined): boolean {
  // 只有显式空库的历史/草稿目标禁止自动执行；普通新 Tab 的 undefined 由连接默认库兜底。
  if (!target?.connectionId?.trim()) return false
  return target.database === undefined || !!target.database.trim()
}

/**
 * 解析新建/重跑 SQL 的目标。
 * - autoRun：只使用显式传入的目标，不允许全局当前库兜底；
 * - 普通打开：未显式传库时可以使用当前浏览库。
 */
export function resolveSqlTabTarget(input: {
  connectionId?: string
  database?: string
  currentConnectionId?: string
  currentDatabase?: string
  autoRun?: boolean
}): SqlExecutionTarget {
  const connectionId = input.connectionId || input.currentConnectionId || ''
  const database = input.database !== undefined
    ? input.database
    : (input.autoRun ? '' : (input.currentDatabase || undefined))
  return { connectionId, database }
}
