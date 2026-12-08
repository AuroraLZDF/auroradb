import { expect, test, type Locator, type Page } from '@playwright/test'
import { FIXTURE, type MockFixture, getTauriCalls, installTauriMock } from './support/tauri-mock'
import { chooseCustomSelect, connectToMockDatabase, openTableTab } from './support/app'

/**
 * 近期修改的功能验证（正常 / 边界 / 异常）：
 *
 * - H-09：文本列空字符串保存为 '' 不再转 NULL；NULL 单元格编辑有「当前为 NULL」徽标；
 *   右键「设置为 NULL」显式置 NULL。（DataTable.vue + utils/tableChanges.ts）
 * - H-13：保存影响 0 行时提示「记录可能已被他人变更或不存在」，不再静默成功。
 *   通过 `window.__e2e.simulateUnchanged` 注入异常（见 support/tauri-mock.ts）。
 * - S 复审遗留：删表前对脏标签先做串行保存确认，取消即中止删表（不产生 DROP）。
 */

/** 含 NULL 单元格的数据集：Bob 的 email 为 NULL，其余与默认 fixture 一致 */
const NULL_FIXTURE: MockFixture = {
  ...FIXTURE,
  rows: [
    [1, 'Alice', 'alice@example.com'],
    [2, 'Bob', null],
  ],
}

/** 列序：行号(0) + id(1) + name(2) + email(3)，尾部还有占位列 */
const EMAIL_COL_INDEX = 3

function rowLocator(page: Page, rowText: string): Locator {
  return page.locator('.table-container tbody tr').filter({ hasText: rowText }).first()
}

function cellLocator(page: Page, rowText: string, colIndex: number = EMAIL_COL_INDEX): Locator {
  return rowLocator(page, rowText).locator('td').nth(colIndex)
}

function saveButton(page: Page): Locator {
  return page.locator('.toolbar-actions button').filter({ hasText: '保存' })
}

/** 单击单元格进入编辑，改值后回车确认（只记录变更，不保存） */
async function editCell(page: Page, rowText: string, value: string, colIndex = EMAIL_COL_INDEX): Promise<void> {
  await cellLocator(page, rowText, colIndex).click()
  const input = page.locator('input.edit-input')
  await expect(input).toBeVisible()
  await input.fill(value)
  await input.press('Enter')
}

/** 打开「保存 → SQL 预览」弹窗，返回 SQL 文本域 */
async function openSavePreview(page: Page): Promise<Locator> {
  await saveButton(page).click()
  const dialog = page.locator('.save-preview-dialog')
  await expect(dialog).toBeVisible()
  return dialog.locator('textarea.result-textarea')
}

/** 确认执行预览弹窗中的 SQL */
async function confirmSave(page: Page): Promise<void> {
  await page.locator('.save-preview-dialog .btn-primary').click()
}

/** 开关 H-13 异常注入（mock 在 apply_table_changes 时读取该标志） */
async function setSimulateUnchanged(page: Page, enabled: boolean): Promise<void> {
  await page.evaluate((value) => {
    const state = (window as unknown as { __e2e?: { simulateUnchanged?: boolean } }).__e2e
    if (state) state.simulateUnchanged = value
  }, enabled)
}

test.describe('近期修改功能验证（H-09 / H-13 / 删表前保存确认）', () => {
  test.beforeEach(async ({ page }) => {
    await installTauriMock(page, NULL_FIXTURE)
    await page.goto('/')
    await connectToMockDatabase(page, NULL_FIXTURE)
    await openTableTab(page)
  })

  test('H-09 正常：编辑 varchar 单元格为新文本，SET 子句带新值且保存后重载可见', async ({ page }) => {
    await editCell(page, 'Alice', 'alice@new.io')

    const sql = await openSavePreview(page)
    await expect(sql).toHaveValue(/UPDATE `users` SET `email` = 'alice@new\.io' WHERE `id` = 1/)

    await confirmSave(page)
    await expect(page.locator('.data-table .toast-message.success')).toContainText('保存成功')

    // mock 已把 UPDATE 回写内存行，重载后应显示新值
    await expect(cellLocator(page, 'Alice').locator('.cell-text')).toHaveText('alice@new.io')

    const calls = await getTauriCalls(page)
    const applyCalls = calls.filter((call) => call.cmd === 'apply_table_changes')
    expect(applyCalls).toHaveLength(1)
    const changes = (applyCalls[0]?.args.changes ?? []) as Array<{ kind: string; sql: string }>
    expect(changes[0]?.kind).toBe('update')
    expect(changes[0]?.sql).toContain("SET `email` = 'alice@new.io'")
  })

  test('H-09 边界：清空 varchar 单元格按空字符串保存，SET 子句为 \'\' 而非 NULL', async ({ page }) => {
    await editCell(page, 'Alice', '')

    const sql = await openSavePreview(page)
    // 关键断言：文本列清空后生成空字符串字面量，不得再生成 `email` = NULL
    await expect(sql).toHaveValue(/SET `email` = ''/)
    await expect(sql).not.toHaveValue(/`email` = NULL/)

    await confirmSave(page)
    await expect(page.locator('.data-table .toast-message.success')).toContainText('保存成功')

    // 重载后单元格是空字符串（有单元格节点、无文本），而不是 'NULL' 占位文本
    const cell = cellLocator(page, 'Alice').locator('.cell-text')
    await expect(cell).toHaveText('')
    await expect(cellLocator(page, 'Alice')).not.toContainText('NULL')

    const calls = await getTauriCalls(page)
    const applyCalls = calls.filter((call) => call.cmd === 'apply_table_changes')
    const changes = (applyCalls[0]?.args.changes ?? []) as Array<{ sql: string }>
    expect(changes[0]?.sql).toContain("`email` = ''")
    expect(changes[0]?.sql).not.toContain('NULL')
  })

  test('H-09 正常：右键「设置为 NULL」生成 SET ... = NULL 并真正置 NULL', async ({ page }) => {
    await cellLocator(page, 'Alice').click({ button: 'right' })

    const menu = page.locator('.data-table .context-menu')
    await expect(menu).toBeVisible()
    await menu.locator('.menu-item').filter({ hasText: '设置为 NULL' }).click()

    const sql = await openSavePreview(page)
    await expect(sql).toHaveValue(/SET `email` = NULL/)
    await expect(sql).not.toHaveValue(/`email` = ''/)

    await confirmSave(page)
    await expect(page.locator('.data-table .toast-message.success')).toContainText('保存成功')

    // 重载后该单元格显示 NULL 占位文本并带 type-null 样式
    const cell = cellLocator(page, 'Alice').locator('.cell-text')
    await expect(cell).toHaveText('NULL')
    await expect(cell).toHaveClass(/type-null/)
  })

  test('H-09 边界：编辑原值为 NULL 的单元格出现「当前为 NULL」徽标，输入后消失', async ({ page }) => {
    const cell = cellLocator(page, 'Bob')
    await expect(cell).toContainText('NULL')
    await cell.click()

    const input = page.locator('input.edit-input')
    await expect(input).toBeVisible()

    const badge = page.locator('.data-table .null-edit-badge')
    await expect(badge).toBeVisible()
    await expect(badge).toHaveText('当前为 NULL')

    // 开始输入后徽标必须消失（editingValue !== ''）
    await input.fill('bob@new.io')
    await expect(badge).toBeHidden()

    // Esc 取消编辑：不得把「输入过又取消」的内容写进变更
    await input.press('Escape')
    await expect(saveButton(page)).toBeDisabled()
    const calls = await getTauriCalls(page)
    expect(calls.filter((call) => call.cmd === 'apply_table_changes')).toHaveLength(0)
  })

  test('H-13 异常：影响 0 行时提示未生效，且数据未真正变更', async ({ page }) => {
    await editCell(page, 'Alice', 'changed@example.com')

    const sql = await openSavePreview(page)
    await expect(sql).toHaveValue(/SET `email` = 'changed@example\.com'/)

    await setSimulateUnchanged(page, true)
    await confirmSave(page)

    const toast = page.locator('.data-table .toast-message.error')
    await expect(toast).toBeVisible()
    await expect(toast).toContainText('未生效')
    await expect(toast).toContainText('记录可能已被他人变更或不存在')

    // 保存流程走完（预览关闭），但 mock 未应用更新：重载后仍是旧值
    await expect(page.locator('.save-preview-dialog')).toHaveCount(0)
    await expect(cellLocator(page, 'Alice')).not.toContainText('changed@example.com')
    await expect(cellLocator(page, 'Alice').locator('.cell-text')).toHaveText('alice@example.com')

    const calls = await getTauriCalls(page)
    expect(calls.filter((call) => call.cmd === 'apply_table_changes')).toHaveLength(1)
  })

  test('H-13 正常：未注入异常时提示保存成功，不出现未生效提示', async ({ page }) => {
    await editCell(page, 'Alice', 'ok@example.com')
    await openSavePreview(page)
    await setSimulateUnchanged(page, false)
    await confirmSave(page)

    const toast = page.locator('.data-table .toast-message.success')
    await expect(toast).toBeVisible()
    await expect(toast).toContainText('保存成功')
    await expect(page.locator('.data-table .toast-message.error')).toHaveCount(0)

    // mock 已应用更新：重载后为新值
    await expect(cellLocator(page, 'Alice').locator('.cell-text')).toHaveText('ok@example.com')
  })

  test('S 复审遗留：脏标签存在时删表先出保存确认，取消后不执行 DROP', async ({ page }) => {
    // 制造脏标签：编辑但不保存
    await editCell(page, 'Alice', 'dirty@example.com')
    await expect(saveButton(page)).toBeEnabled()

    await page
      .locator('.sidebar-left .object-item')
      .filter({ hasText: FIXTURE.table })
      .first()
      .click({ button: 'right' })
    const menu = page.locator('.context-menu:visible')
    await expect(menu).toBeVisible()
    await menu.locator('.menu-item').filter({ hasText: '删除表格' }).click()

    // 第一步：删表危险确认（要求勾选「我已知晓」后才能确认）
    const danger = page.locator('.confirm-overlay .confirm-dialog')
    await expect(danger).toBeVisible()
    await expect(danger.locator('.confirm-message')).toContainText(`确定要删除表格 "${FIXTURE.table}" 吗？`)
    await danger.locator('.confirm-ack input').check()
    await danger.locator('.confirm-btn--danger').click()

    // 第二步：脏标签保存确认（串行关闭链路复用）；取消必须中止删表
    const closeConfirm = page.locator('.data-table .modal-overlay .confirm-dialog')
    await expect(closeConfirm).toBeVisible()
    await expect(closeConfirm).toContainText('当前表有未保存的修改，是否保存？')
    await closeConfirm.locator('button').filter({ hasText: /^取消$/ }).click()
    await expect(closeConfirm).toHaveCount(0)

    // 表未被删除：Tab 仍在、标签仍是脏状态，且从未产生 DROP / 保存调用
    await expect(page.locator('.tab-bar .tab-title').filter({ hasText: FIXTURE.table }).first()).toBeVisible()
    await expect(saveButton(page)).toBeEnabled()
    const calls = await getTauriCalls(page)
    const dropCalls = calls.filter(
      (call) => call.cmd === 'execute_sql' && String(call.args.sql ?? '').toUpperCase().includes('DROP TABLE'),
    )
    expect(dropCalls, '取消保存确认后不得执行 DROP TABLE').toHaveLength(0)
    expect(calls.filter((call) => call.cmd === 'apply_table_changes')).toHaveLength(0)
  })
})

test.describe('SQL Tab 数据库绑定持久化（S-05 回归）', () => {
  test('切换页面后手动选择的数据库不丢失，且可直接执行', async ({ page }) => {
    // 对象树带第二个数据库，才能复现「手动改选 ≠ 建表时默认绑定」的用户场景
    const multiDbFixture: MockFixture = { ...FIXTURE, extraDatabases: ['shop_2'] }
    await installTauriMock(page, multiDbFixture)
    await page.goto('/')
    await connectToMockDatabase(page, multiDbFixture)

    // 展开连接加载对象树（数据库下拉的选项来自这里，含 shop 与 shop_2）
    const connection = page.locator('.sidebar-left .connection-item:not(.saved)').first()
    const databaseItem = page.locator('.database-item:not(.new-database)').first()
    if (!(await databaseItem.isVisible())) {
      await connection.locator('.expand-icon').click()
    }
    await expect(page.locator('.database-item:not(.new-database)').filter({ hasText: 'shop_2' })).toBeVisible()

    // 新建查询：建 Tab 时已绑定连接默认库 shop
    await page.locator('button[title="新建查询"]').click()
    const sqlView = page.locator('.sql-view')
    await expect(sqlView).toBeVisible()
    const dbSelect = sqlView.locator('.database-select')
    await expect(dbSelect).toContainText('shop')

    // 手动改选到 shop_2（写入 editorTabs store，MainContent 的 tab 对象仍是 shop）
    await chooseCustomSelect(page, dbSelect.locator('.select-trigger'), 'shop_2')
    await expect(dbSelect).toContainText('shop_2')

    // 切到对象页再切回查询 Tab（SqlEditor 卸载后重挂载）
    await page.locator('.tab-bar .tab-item').filter({ hasText: '对象' }).click()
    await page.locator('.tab-bar .tab-item').filter({ hasText: 'Query 1' }).click()

    // 关键断言 1：重挂载后恢复手动选择的 shop_2（修复前会回落显示建 Tab 时的 shop）
    const dbSelectRestored = page.locator('.sql-view .database-select')
    await expect(dbSelectRestored).toContainText('shop_2')

    // 关键断言 2：不重新选库即可直接执行（修复前会报「请先选择要执行 SQL 的数据库」）
    const editor = page.locator('.sql-view .cm-host .cm-content')
    await editor.click()
    await page.keyboard.insertText('SELECT * FROM users')
    await page.locator('.sql-view .btn-execute').click()
    await expect(page.locator('.result-panel .result-header')).toContainText('执行成功')
  })

  test('异常：执行失败后编辑器仍可继续编辑并重新执行', async ({ page }) => {
    await installTauriMock(page, FIXTURE)
    await page.goto('/')
    await connectToMockDatabase(page, FIXTURE)

    // 展开连接加载对象树
    const connection = page.locator('.sidebar-left .connection-item:not(.saved)').first()
    const databaseItem = page.locator('.database-item:not(.new-database)').first()
    if (!(await databaseItem.isVisible())) {
      await connection.locator('.expand-icon').click()
    }
    await expect(databaseItem).toBeVisible()

    await page.locator('button[title="新建查询"]').click()
    const sqlView = page.locator('.sql-view')
    await expect(sqlView).toBeVisible()

    // 注入执行失败：模拟真实 MySQL 语法错误
    await page.evaluate(() => {
      const state = (window as unknown as { __e2e?: { simulateSqlError?: boolean } }).__e2e
      if (state) state.simulateSqlError = true
    })
    const editor = page.locator('.sql-view .cm-host .cm-content')
    await editor.click()
    // 多行 INSERT（12 行），错误消息声称 "at line 13"（超出文档行数），复刻用户场景
    await page.keyboard.insertText(
      [
        'INSERT INTO orders (id, user_id, amount) VALUES',
        '  (1, 1, 100),',
        '  (2, 1, 200),',
        '  (3, 2, 50),',
        '  (4, 2, 60),',
        '  (5, 3, 70),',
        '  (6, 3, 80),',
        '  (7, 4, 90),',
        '  (8, 4, 10),',
        '  (9, 5, 20),',
        '  (10, 5, 30),',
        '  (11, 6, 40);',
      ].join('\n'),
    )
    await page.locator('.sql-view .btn-execute').click()
    await expect(page.locator('.result-panel .result-header')).toContainText('执行失败')
    await expect(page.locator('.result-panel')).toContainText('You have an error in your SQL syntax')

    // 失败后编辑器被 scrollIntoView 滚到错误行（文档末尾），
    // 验证滚轮仍可向上滚动查看 SQL 开头（用户实测反馈：无法滚动查看完整 SQL）
    await editor.hover()
    await page.mouse.wheel(0, -600)
    const firstLine = page.locator('.sql-view .cm-host .cm-line').first()
    await expect(firstLine).toBeInViewport({ ratio: 0.5 })

    // 关闭注入，验证失败后编辑器仍可编辑并成功重新执行
    await page.evaluate(() => {
      const state = (window as unknown as { __e2e?: { simulateSqlError?: boolean } }).__e2e
      if (state) state.simulateSqlError = false
    })
    await editor.click()
    await page.keyboard.press('ControlOrMeta+a')
    await page.keyboard.insertText('SELECT * FROM users')
    await expect(page.locator('.sql-view .cm-host .cm-content')).toContainText('SELECT * FROM users')

    await page.locator('.sql-view .btn-execute').click()
    await expect(page.locator('.result-panel .result-header')).toContainText('执行成功')
  })
})
