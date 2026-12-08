import { describe, expect, it } from 'vitest'
import { canAutoRunSql, resolveSqlTabTarget } from './sqlTarget'

describe('sql tab target', () => {
  it('历史重跑保留显式连接和数据库', () => {
    const target = resolveSqlTabTarget({
      connectionId: 'conn-a',
      database: 'history_db',
      currentConnectionId: 'conn-b',
      currentDatabase: 'browse_db',
      autoRun: true,
    })
    expect(target).toEqual({ connectionId: 'conn-a', database: 'history_db' })
    expect(canAutoRunSql(target)).toBe(true)
  })

  it('历史记录缺数据库时不使用全局当前库，也不自动执行', () => {
    const target = resolveSqlTabTarget({
      connectionId: 'conn-a',
      database: '',
      currentConnectionId: 'conn-b',
      currentDatabase: 'wrong_db',
      autoRun: true,
    })
    expect(target.database).toBe('')
    expect(canAutoRunSql(target)).toBe(false)
  })

  it('旧记录完全没有 database 字段时同样禁止自动执行', () => {
    const target = resolveSqlTabTarget({
      connectionId: 'conn-a',
      currentDatabase: 'wrong_db',
      autoRun: true,
    })
    expect(target.database).toBe('')
    expect(canAutoRunSql(target)).toBe(false)
  })

  it('普通打开 SQL 时可以使用当前浏览库', () => {
    const target = resolveSqlTabTarget({
      currentConnectionId: 'conn-a',
      currentDatabase: 'browse_db',
    })
    expect(target).toEqual({ connectionId: 'conn-a', database: 'browse_db' })
    expect(canAutoRunSql(target)).toBe(true)
  })

  it('缺少连接时禁止自动执行', () => {
    expect(canAutoRunSql({ connectionId: '', database: 'db' })).toBe(false)
    expect(canAutoRunSql({ connectionId: 'conn', database: '  ' })).toBe(false)
  })
})
