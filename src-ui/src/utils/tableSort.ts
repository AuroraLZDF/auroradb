/**
 * 数据表格排序状态机：每列按 无排序 → 升序 → 降序 → 无排序 循环流转，
 * 多个字段可同时参与排序（规则按点击顺序生效，后者为次级排序）。
 *
 * 「重置所有排序」即清空全部规则（恢复默认主键顺序）；
 * 单列排序是本状态机的特例（规则列表长度为 1）。
 */

export type SortDirection = 'Asc' | 'Desc'

export interface SortRule {
  /** 列名 */
  column: string
  direction: SortDirection
}

/** 排序状态：规则列表，按点击顺序生效；空数组表示未排序 */
export type SortState = SortRule[]

/** 无排序状态：恢复表格默认（主键）顺序 */
export const CLEARED_SORT_STATE: SortState = []

/** 是否存在生效的排序规则 */
export function isSortActive(state: SortState): boolean {
  return state.length > 0
}

/**
 * 计算点击表头后的下一个排序状态（其它列的规则保持不变）：
 * - 点击未排序列 → 该列升序，追加到规则末尾
 * - 点击升序列 → 该列降序，保持原有优先级位置
 * - 点击降序列 → 取消该列排序（从规则中移除）
 */
export function nextSortState(state: SortState, clickedColumn: string): SortState {
  const index = state.findIndex(rule => rule.column === clickedColumn)
  if (index === -1) {
    return [...state, { column: clickedColumn, direction: 'Asc' }]
  }
  const current = state[index]
  if (!current) return [...state]
  if (current.direction === 'Asc') {
    const next = [...state]
    next[index] = { column: clickedColumn, direction: 'Desc' }
    return next
  }
  return state.filter((_, i) => i !== index)
}

/** 取消指定列的排序（表头「取消排序」按钮），其余规则保持不变 */
export function removeSortRule(state: SortState, column: string): SortState {
  return state.filter(rule => rule.column !== column)
}

/** 查找列当前的排序规则及优先级序号（0 起），未排序返回 undefined */
export function sortRuleFor(
  state: SortState,
  column: string
): { rule: SortRule; index: number } | undefined {
  const index = state.findIndex(rule => rule.column === column)
  const rule = state[index]
  if (index === -1 || !rule) return undefined
  return { rule, index }
}
