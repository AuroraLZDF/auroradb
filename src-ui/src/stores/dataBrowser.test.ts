import { beforeEach, describe, expect, it, vi } from 'vitest'
import { createPinia, setActivePinia } from 'pinia'
import { useDataBrowserStore } from './dataBrowser'

const invokeMock = vi.fn()
vi.mock('@tauri-apps/api/core', () => ({ invoke: (...args: unknown[]) => invokeMock(...args) }))
vi.stubGlobal('window', { __TAURI_INTERNALS__: {} })

const sampleResult = {
  columns: [{ name: 'id', data_type: 'int' }],
  rows: [[1]],
  execution_time_ms: 3,
  rows_returned: 1,
}

describe('dataBrowser 查询结果缓存', () => {
  beforeEach(() => {
    setActivePinia(createPinia())
    invokeMock.mockReset()
  })

  it('未写入时返回默认值，避免调用方判空', () => {
    const store = useDataBrowserStore()
    expect(store.getQueryResult('tab-a')).toBeNull()
    expect(store.getQueryError('tab-a')).toBe('')
    expect(store.getQueryStatements('tab-a')).toEqual([])
    expect(store.getDatabaseTables('db')).toEqual([])
  })

  it('结果按 tabId 隔离，互不覆盖', () => {
    const store = useDataBrowserStore()
    const other = { ...sampleResult, rows: [[2]], rows_returned: 1 }

    store.setQueryResult('tab-a', sampleResult)
    store.setQueryResult('tab-b', other)

    expect(store.getQueryResult('tab-a')).toEqual(sampleResult)
    expect(store.getQueryResult('tab-b')).toEqual(other)
  })

  it('错误信息按 tabId 缓存', () => {
    const store = useDataBrowserStore()
    store.setQueryError('tab-a', 'Table not found')
    expect(store.getQueryError('tab-a')).toBe('Table not found')
    expect(store.getQueryError('tab-b')).toBe('')
  })

  it('多语句结果保留每条语句的 SQL、结果与失败原因', () => {
    const store = useDataBrowserStore()
    const statements = [
      { sql: 'SELECT 1', result: sampleResult, error: '' },
      { sql: 'SELECT * FROM missing', result: null, error: 'Table not found' },
      { sql: 'SELECT 2', result: null, error: '', cancelled: true },
    ]

    store.setQueryStatements('tab-a', statements)

    const cached = store.getQueryStatements('tab-a')
    expect(cached).toHaveLength(3)
    expect(cached[0]?.sql).toBe('SELECT 1')
    expect(cached[1]?.error).toBe('Table not found')
    expect(cached[2]?.cancelled).toBe(true)
  })

  it('清理只影响目标 tab，单条结果/错误/多语句一并移除', () => {
    const store = useDataBrowserStore()
    store.setQueryResult('tab-a', sampleResult)
    store.setQueryError('tab-a', 'boom')
    store.setQueryStatements('tab-a', [{ sql: 'SELECT 1', result: sampleResult, error: '' }])
    store.setQueryResult('tab-b', sampleResult)

    store.clearQueryResult('tab-a')

    expect(store.getQueryResult('tab-a')).toBeNull()
    expect(store.getQueryError('tab-a')).toBe('')
    expect(store.getQueryStatements('tab-a')).toEqual([])
    expect(store.getQueryResult('tab-b')).toEqual(sampleResult)
  })
})

describe('dataBrowser 表数据归属与请求代次', () => {
  beforeEach(() => {
    setActivePinia(createPinia())
    invokeMock.mockReset()
  })

  it('加载开始即清除旧数据归属，成功后绑定连接/库/表', async () => {
    const store = useDataBrowserStore()
    store.tableData = sampleResult as never
    store.tableDataContext = { connectionId: 'old', database: 'old_db', table: 'old_t' }
    invokeMock.mockResolvedValue(sampleResult)

    const promise = store.loadTableData('conn-a', 'db_a', 'users')
    expect(store.tableData).toBeNull()
    expect(store.tableDataContext).toBeNull()
    await promise

    expect(store.tableDataContext).toEqual({ connectionId: 'conn-a', database: 'db_a', table: 'users' })
  })

  it('失败后不恢复旧数据或归属', async () => {
    const store = useDataBrowserStore()
    store.tableData = sampleResult as never
    invokeMock.mockRejectedValue(new Error('boom'))

    await expect(store.loadTableData('conn-a', 'db_a', 'users')).rejects.toThrow('boom')
    expect(store.tableData).toBeNull()
    expect(store.tableDataContext).toBeNull()
  })

  it('旧请求晚返回不会覆盖新目标的数据', async () => {
    const store = useDataBrowserStore()
    let resolveOld: (value: unknown) => void = () => {}
    const oldPromise = new Promise(resolve => { resolveOld = resolve })
    invokeMock
      .mockImplementationOnce(() => oldPromise)
      .mockResolvedValueOnce({ ...sampleResult, rows: [[2]] })

    const oldRequest = store.loadTableData('conn-a', 'db_a', 'old_table')
    await store.loadTableData('conn-a', 'db_a', 'new_table')
    resolveOld(sampleResult)
    await oldRequest

    expect(store.tableDataContext?.table).toBe('new_table')
    expect(store.tableData?.rows).toEqual([[2]])
  })
})

describe('dataBrowser 分页状态', () => {
  beforeEach(() => {
    setActivePinia(createPinia())
  })

  it('切换每页条数后回到第一页', () => {
    const store = useDataBrowserStore()
    store.setPage(5)
    store.setPageSize(200)

    expect(store.pageSize).toBe(200)
    expect(store.page).toBe(1)
  })
})
