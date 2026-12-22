/**
 * 列表键盘导航：上下方向键在当前列表项间移动选中项，
 * 自动聚焦新项并滚动到可视区域内（block: 'nearest'）。
 */
export interface ListKeyboardNavOptions {
  /** 列表项选择器，用于从事件目标定位当前项 */
  itemSelector: string
  /** 获取当前可见列表项元素（按显示顺序） */
  getItems: () => HTMLElement[]
  /** 焦点不在任何列表项上时的当前选中项索引 */
  getActiveIndex?: () => number
  /** 选中某一项 */
  onActivate?: (index: number, item: HTMLElement) => void
  /** 焦点实际落点（默认列表项自身） */
  getFocusTarget?: (item: HTMLElement) => HTMLElement | null
}

export function useListKeyboardNav(options: ListKeyboardNavOptions) {
  function focusItem(item: HTMLElement) {
    const target = options.getFocusTarget?.(item) ?? item
    target.focus({ preventScroll: true })
    item.scrollIntoView({ block: 'nearest' })
  }

  function handleKeydown(event: KeyboardEvent) {
    if (event.key !== 'ArrowUp' && event.key !== 'ArrowDown') return
    if (event.altKey || event.ctrlKey || event.metaKey || event.shiftKey) return

    const target = event.target as HTMLElement | null
    if (!target) return
    // 文本输入类元素内部的方向键保留给光标/原生控件（复选框、单选框除外）
    if (target.closest('input:not([type="checkbox"]):not([type="radio"]), textarea, select, [contenteditable="true"]')) {
      return
    }

    const targetItem = target.closest(options.itemSelector) as HTMLElement | null
    // 仅处理列表项内或列表容器本身触发的方向键，避免误拦截嵌套区域的按键
    if (!targetItem && target !== event.currentTarget) return

    const items = options.getItems().filter(item => item.offsetParent !== null)
    if (items.length === 0) return

    const currentIndex = targetItem ? items.indexOf(targetItem) : -1
    if (targetItem && currentIndex === -1) return

    const baseIndex = currentIndex !== -1 ? currentIndex : (options.getActiveIndex?.() ?? -1)
    const delta = event.key === 'ArrowDown' ? 1 : -1
    const rawNextIndex = baseIndex === -1 ? (delta > 0 ? 0 : items.length - 1) : baseIndex + delta
    const nextIndex = Math.max(0, Math.min(items.length - 1, rawNextIndex))

    // 方向键用于列表导航，阻止外层容器随之滚动
    event.preventDefault()
    event.stopPropagation()

    if (nextIndex === baseIndex) {
      const currentItem = items[nextIndex]
      if (currentIndex === -1 && currentItem) focusItem(currentItem)
      return
    }

    const nextItem = items[nextIndex]
    if (!nextItem) return
    options.onActivate?.(nextIndex, nextItem)
    focusItem(nextItem)
  }

  return { handleKeydown }
}
