import { describe, it, expect } from 'vitest'
import {
  CLEARED_SORT_STATE,
  isSortActive,
  nextSortState,
  removeSortRule,
  sortRuleFor,
  type SortState
} from './tableSort'

describe('tableSort 多列排序状态机', () => {
  it('点击未排序列追加升序规则（无排序 → 升序）', () => {
    const next = nextSortState(CLEARED_SORT_STATE, 'id')
    expect(next).toEqual([{ column: 'id', direction: 'Asc' }])
  })

  it('点击升序列切换为降序（升序 → 降序），保持优先级位置', () => {
    const state: SortState = [
      { column: 'id', direction: 'Asc' },
      { column: 'name', direction: 'Desc' }
    ]
    const next = nextSortState(state, 'id')
    expect(next).toEqual([
      { column: 'id', direction: 'Desc' },
      { column: 'name', direction: 'Desc' }
    ])
  })

  it('点击降序列取消该列排序（降序 → 无排序），其它列规则保留', () => {
    const state: SortState = [
      { column: 'id', direction: 'Desc' },
      { column: 'name', direction: 'Asc' }
    ]
    const next = nextSortState(state, 'id')
    expect(next).toEqual([{ column: 'name', direction: 'Asc' }])
  })

  it('单列完整循环：无排序 → 升序 → 降序 → 无排序', () => {
    let state: SortState = CLEARED_SORT_STATE
    state = nextSortState(state, 'name')
    expect(state).toEqual([{ column: 'name', direction: 'Asc' }])
    state = nextSortState(state, 'name')
    expect(state).toEqual([{ column: 'name', direction: 'Desc' }])
    state = nextSortState(state, 'name')
    expect(state).toEqual(CLEARED_SORT_STATE)
  })

  it('多列同时生效：点击顺序即排序优先级，新列追加到末尾', () => {
    let state: SortState = CLEARED_SORT_STATE
    state = nextSortState(state, 'grp')
    state = nextSortState(state, 'created_at')
    expect(state).toEqual([
      { column: 'grp', direction: 'Asc' },
      { column: 'created_at', direction: 'Asc' }
    ])
    // 首列切降序不影响次列
    state = nextSortState(state, 'grp')
    expect(state).toEqual([
      { column: 'grp', direction: 'Desc' },
      { column: 'created_at', direction: 'Asc' }
    ])
  })

  it('removeSortRule 只移除指定列，等价于点击降序列后的取消', () => {
    const state: SortState = [
      { column: 'id', direction: 'Desc' },
      { column: 'name', direction: 'Asc' }
    ]
    expect(removeSortRule(state, 'name')).toEqual([{ column: 'id', direction: 'Desc' }])
    expect(removeSortRule(state, 'missing')).toEqual(state)
  })

  it('sortRuleFor 返回规则与优先级序号，未排序返回 undefined', () => {
    const state: SortState = [
      { column: 'grp', direction: 'Asc' },
      { column: 'id', direction: 'Desc' }
    ]
    expect(sortRuleFor(state, 'id')).toEqual({ rule: { column: 'id', direction: 'Desc' }, index: 1 })
    expect(sortRuleFor(state, 'missing')).toBeUndefined()
  })

  it('isSortActive 正确区分有排序与无排序', () => {
    expect(isSortActive(CLEARED_SORT_STATE)).toBe(false)
    expect(isSortActive([{ column: 'id', direction: 'Asc' }])).toBe(true)
  })
})
