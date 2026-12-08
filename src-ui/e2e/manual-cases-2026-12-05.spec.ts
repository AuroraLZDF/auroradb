import { expect, test, type Locator, type Page } from '@playwright/test'
import { FIXTURE, type MockFixture, getTauriCalls, installTauriMock } from './support/tauri-mock'
import { chooseCustomSelect, connectToMockDatabase, openDatabase } from './support/app'

/**
 * 手动用例的自动化等价回归（对应 docs/manual-test-cases-2026-12-05.md）：
 *
 * - TC-08：翻页后旧页选择被清空（S-01 行身份），删除只按当前页确选行的主键。
 * - TC-09：同一行多列编辑共用一次快照，合并为一条 UPDATE 且 WHERE 用原始主键（S-02）。
 * - TC-21：断连前脏标签先出保存确认，取消则中止断连（S-04）。
 * - TC-23：批量关闭相邻 Tab 后自动激活的 Tab 立即可编辑，无需再点一次（S 复审遗留-3）。
 *
 * 说明：mock 的 Tauri 后端无法复现真实 MySQL 的事务隔离/外部变更，
 * TC-07（外部变更并发）、TC-11/12（事务）等由真实数据库集成测试与
 * crates/core 单测覆盖（见 docs/manual-test-cases-2026-12-05.md 结果汇总）。
 */

/** 120 行数据集：默认每页 100 行共 2 页，切成 50 行/页后共 3 页，避免触发大页虚拟滚动 */
const PAGING_FIXTURE: MockFixture = {
  ...FIXTURE,
  rows: Array.from({ length: 120 }, (_, i) => [i + 1, `user${i + 1}`, `u${i + 1}@example.com`]),
}

function tableRow(page: Page, rowText: string): Locator {
  return page.locator('.table-container tbody tr').filter({ hasText: rowText }).first()
}

function saveButton(page: Page): Locator {
  return page.locator('.toolbar-actions button').filter({ hasText: '保存' })
}

/** 双击侧栏表名打开数据浏览 Tab（不假设首行内容） */
async function openTableTab(page: Page, table: string): Promise<void> {
  await openDatabase(page)
  await page
    .locator('.sidebar-left .object-item')
    .filter({ hasText: table })
    .first()
    .dblclick()
  await expect(page.locator('.tab-bar .tab-title').filter({ hasText: table }).first()).toBeVisible()
  await expect(page.locator('.table-container')).toBeVisible()
}

/** 单击单元格进入编辑、改值后回车（只记录变更，不保存） */
async function editCell(page: Page, rowText: string, colIndex: number, value: string): Promise<void> {
  await tableRow(page, rowText).locator('td').nth(colIndex).click()
  const input = page.locator('input.edit-input')
  await expect(input).toBeVisible()
  await input.fill(value)
  await input.press('Enter')
}

test.describe('TC-08 翻页/排序后删除不串行（S-01）', () => {
  test('翻页后旧页选择清空，删除只含第二页确选行的主键', async ({ page }) => {
    await installTauriMock(page, PAGING_FIXTURE)
    await page.goto('/')
    await connectToMockDatabase(page, PAGING_FIXTURE)
    await openTableTab(page, 'users')
    await expect(page.locator('.table-footer .row-info')).toContainText('第 1-100 行，共 120 行')

    // 切成 50 行/页：总 3 页且不触发虚拟滚动，方便按内容定位行
    await chooseCustomSelect(page, page.locator('.table-footer .page-size .select-trigger'), '50 行/页')
    await expect(page.locator('.table-footer .row-info')).toContainText('第 1-50 行，共 120 行')

    // 第 1 页勾选第 1 行（id=1，user1）
    const firstRow = tableRow(page, 'user1')
    await firstRow.locator('td.row-number').click()
    await expect(firstRow).toHaveClass(/selected/)

    // 翻到第 2 页：旧页选择被清空，不会带入第 2 页第 1 行
    await page.locator('.table-footer .pagination button').filter({ hasText: '下一页' }).click()
    await expect(page.locator('.table-footer .row-info')).toContainText('第 51-100 行，共 120 行')
    await expect(page.locator('.table-container tbody tr.selected')).toHaveCount(0)

    // 勾选第 2 页第 1 行（id=51，user51）并删除
    const page2First = tableRow(page, 'user51')
    await page2First.locator('td.row-number').click()
    await expect(page2First).toHaveClass(/selected/)
    await page.locator('.toolbar-actions button').filter({ hasText: '删除' }).click()
    await saveButton(page).click()

    // 预览 SQL 的 WHERE 必须是第 2 页确选行的主键 51，而不是旧页的 1
    const sql = page.locator('.save-preview-dialog textarea.result-textarea')
    await expect(sql).toHaveValue(/DELETE FROM `users` WHERE `id` = 51/)
    await expect(sql).not.toHaveValue(/`id` = 1\b/)

    // 取消执行：本用例只验证 SQL 形态
    await page.locator('.save-preview-dialog .btn-secondary').click()
  })
})

test.describe('TC-09 同行多列编辑共用一次快照（S-02）', () => {
  test('先改主键再改其他列，合并为一条 UPDATE 且 WHERE 用原始主键', async ({ page }) => {
    await installTauriMock(page, FIXTURE)
    await page.goto('/')
    await connectToMockDatabase(page, FIXTURE)
    await openTableTab(page, 'users')

    // 列序：行号(0) + id(1) + name(2) + email(3)
    await editCell(page, 'Alice', 1, '3')
    await editCell(page, 'Alice', 2, 'Alicia')
    await saveButton(page).click()

    const sql = page.locator('.save-preview-dialog textarea.result-textarea')
    await expect(sql).toHaveValue(/UPDATE `users` SET/)
    // 合并为一条 UPDATE：主键新值 '3' 只出现在 SET，WHERE 仍用原始主键 1
    await expect(sql).toHaveValue(/SET `id` = '3', `name` = 'Alicia'/)
    await expect(sql).toHaveValue(/WHERE `id` = 1/)
    await expect(sql).not.toHaveValue(/WHERE `id` = 3/)

    const updateCount = (await sql.inputValue()).match(/UPDATE/g)?.length ?? 0
    expect(updateCount, '同行多列必须合并为一条 UPDATE').toBe(1)
  })
})

test.describe('TC-21 断连前脏标签逐个确认（S-04）', () => {
  test('取消保存确认后中止断连，连接与脏标签均保留', async ({ page }) => {
    await installTauriMock(page, FIXTURE)
    await page.goto('/')
    await connectToMockDatabase(page, FIXTURE)
    await openTableTab(page, 'users')

    // 制造脏标签
    await editCell(page, 'Alice', 3, 'dirty@example.com')
    await expect(saveButton(page)).toBeEnabled()

    // 右键活跃连接 → 断开连接
    await page
      .locator('.sidebar-left .connection-item:not(.saved)')
      .first()
      .click({ button: 'right' })
    const menu = page.locator('.context-menu:visible')
    await expect(menu).toBeVisible()
    await menu.locator('.menu-item').filter({ hasText: '断开连接' }).click()

    // 先出现脏标签保存确认，而不是直接断连
    const confirm = page.locator('.data-table .modal-overlay .confirm-dialog')
    await expect(confirm).toBeVisible()
    await expect(confirm).toContainText('当前表有未保存的修改，是否保存？')
    await confirm.locator('button').filter({ hasText: /^取消$/ }).click()

    // 取消后：连接仍在、标签仍是脏状态、从未发起 disconnect
    await expect(page.locator('.sidebar-left .connection-item:not(.saved)').first()).toBeVisible()
    await expect(page.locator('.tab-bar .tab-title').filter({ hasText: 'users' }).first()).toBeVisible()
    await expect(saveButton(page)).toBeEnabled()
    const calls = await getTauriCalls(page)
    expect(calls.filter((call) => call.cmd === 'disconnect')).toHaveLength(0)
  })

  test('反向校验：无脏标签时断开连接直接执行', async ({ page }) => {
    await installTauriMock(page, FIXTURE)
    await page.goto('/')
    await connectToMockDatabase(page, FIXTURE)
    await openTableTab(page, 'users')

    await page
      .locator('.sidebar-left .connection-item:not(.saved)')
      .first()
      .click({ button: 'right' })
    const menu = page.locator('.context-menu:visible')
    await expect(menu).toBeVisible()
    await menu.locator('.menu-item').filter({ hasText: '断开连接' }).click()

    // 不出现保存确认；断连后回到欢迎页，disconnect 命令已发出
    await expect(page.locator('.data-table .modal-overlay .confirm-dialog')).toHaveCount(0)
    await expect(page.locator('.welcome h2')).toContainText('欢迎使用 AuroraDB')
    const calls = await getTauriCalls(page)
    expect(calls.filter((call) => call.cmd === 'disconnect')).toHaveLength(1)
  })
})

test.describe('TC-23 批量关闭后相邻 Tab 直接可编辑（S 复审遗留-3）', () => {
  test('关闭表 Tab 后自动激活的相邻 Tab 点击单元格即可编辑', async ({ page }) => {
    await installTauriMock(page, FIXTURE)
    await page.goto('/')
    await connectToMockDatabase(page, FIXTURE)

    // 依次打开 users / orders / products 三个表 Tab（保持干净，避免切换确认弹窗）。
    // removeTab 的自动激活语义是「数组中的前一个 Tab」。
    await openTableTab(page, 'users')
    await openTableTab(page, 'orders')
    await openTableTab(page, 'products')

    // 关闭 products（最后一个）→ 自动激活相邻的 orders
    await page
      .locator('.tab-bar .tab-item')
      .filter({ hasText: 'products' })
      .first()
      .locator('.tab-close')
      .click()
    const ordersItem = page.locator('.tab-bar .tab-item').filter({ hasText: 'orders' }).first()
    await expect(ordersItem).toHaveClass(/active/)
    await expect(page.locator('.table-container')).toBeVisible()

    // 关键断言：自动激活的 Tab 立即可编辑——单击单元格直接进入编辑，无需先点一次表
    await tableRow(page, '100').locator('td').nth(2).click()
    await expect(page.locator('input.edit-input')).toBeVisible()
    await page.locator('input.edit-input').press('Escape')

    // 再关闭 orders → 自动激活 users，同样立即可编辑
    await ordersItem.locator('.tab-close').click()
    const usersItem = page.locator('.tab-bar .tab-item').filter({ hasText: 'users' }).first()
    await expect(usersItem).toHaveClass(/active/)
    await expect(page.locator('.table-container')).toBeVisible()
    await expect(page.locator('.table-container')).toContainText('Alice')

    await tableRow(page, 'Alice').locator('td').nth(3).click()
    await expect(page.locator('input.edit-input')).toBeVisible()
    await page.locator('input.edit-input').fill('Alice-edited')
    await page.locator('input.edit-input').press('Enter')

    // 编辑会话正常：可走保存预览流程
    await saveButton(page).click()
    const sql = page.locator('.save-preview-dialog textarea.result-textarea')
    await expect(sql).toHaveValue(/UPDATE `users` SET `email` = 'Alice-edited' WHERE `id` = 1/)
    await page.locator('.save-preview-dialog .btn-secondary').click()
  })
})
