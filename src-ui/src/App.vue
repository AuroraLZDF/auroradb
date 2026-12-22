<template>
  <div class="app" :class="{ 'modal-open': hasOpenModal }">
    <HeaderToolbar
      :active-tool="activeTool"
      :info-panel-open="infoPanelOpen"
      @toggle-sidebar="sidebarOpen = !sidebarOpen"
      @toggle-panel="infoPanelOpen = !infoPanelOpen"
      @open-connection-form="openConnectionForm"
      @open-new-query-tab="openNewQueryTab"
      @open-new-console-tab="openNewConsoleTab"
      @open-schema-diff="handleOpenSchemaDiff"
      @open-ai-settings="showAiSettings = true"
      @open-er-diagram="handleOpenErDiagram"
      @open-monitor="handleOpenMonitor"
      @open-backup="handleOpenBackup"
      @open-global-search="handleOpenGlobalSearch"
      @open-history="showHistory = true"
      @open-about="showAbout = true"
    />

    <!-- 更新横幅：启动静默检查发现新版本时出现；「稍后」本次会话不再提醒该版本 -->
    <transition name="banner-slide">
      <div v-if="updateBannerVisible" class="update-banner" role="status">
        <span class="update-banner-text">
          {{ t('header.updateBanner', { version: updaterStore.availableVersion }) }}
        </span>
        <button
          class="update-banner-action"
          @click="updaterStore.showUpdateDialog = true"
        >
          {{ t('header.updateBannerAction') }}
        </button>
        <button
          class="update-banner-dismiss"
          :title="t('header.updateLater')"
          :aria-label="t('header.updateLater')"
          @click="updaterStore.dismissUpdateBanner()"
        >
          <X :size="14" />
        </button>
      </div>
    </transition>

    <div
      class="app-body"
      :class="{ 'sidebar-open': sidebarOpen, 'panel-open': infoPanelOpen && !isDesktop }"
      @click.self="closeDrawers"
    >
      <!-- 左侧：连接树 -->
      <div
        class="sidebar-left"
        :style="{ width: leftWidth + 'px' }"
      >
        <ConnectionTree
          :tree-items="connectionTree"
          :current-connection="currentConnection"
          :expanded-connections="expandedConnections"
          :expanded-databases="expandedDatabases"
          :expanded-categories="expandedCategories"
          :active-databases="activeDatabases"
          :selected-database="selectedDatabase"
          :selected-table="selectedTable"
          :selected-info-type="selectedInfoType"
          :selected-info-data="selectedInfoData"
          :connection-databases="connectionDatabases"
          :connection-database-tables="connectionDatabaseTables"
          @open-saved-connection="openSavedConnection"
          @show-saved-connection-menu="showSavedConnectionContextMenu"
          @select-connection="selectConnection"
          @show-active-connection-menu="showActiveConnectionContextMenu"
          @toggle-connection="toggleConnection"
          @select-database="selectDatabase"
          @dblclick-database="handleDatabaseDblClick"
          @show-database-menu="showDatabaseContextMenu"
          @toggle-database-expand="toggleDatabaseExpand"
          @toggle-category="toggleCategory"
          @select-table="selectTable"
          @dblclick-table="openTable"
          @show-table-menu="showTableContextMenu"
          @select-object="selectObject"
          @dblclick-object="openObjectDefinition"
          @new-database="handleNewDatabase"
        />
      </div>

      <!-- 左分隔条 -->
      <div class="resizer resizer-left" @mousedown="startResize('left', $event)"></div>

      <!-- 中间：主内容区 -->
      <MainContent
        :width="middleWidth"
        :current-connection="currentConnection"
        :selected-database="selectedDatabase"
        :connection-database-tables="connectionDatabaseTables"
        ref="mainContentRef"
        @new-query="openNewQueryTab"
        @new-connection="openConnectionForm"
        @select-table="onSelectTableFromObjects"
        @open-table="onOpenTableFromObjects"
        @show-table-menu="showTableContextMenu"
        @table-tab-closed="onTableTabClosed"
      />

      <!-- 右分隔条 -->
      <div
        v-if="showInfoPanel"
        class="resizer resizer-right"
        @mousedown="startResize('right', $event)"
      ></div>

      <!-- 右侧：信息面板（按需出现，选中连接/库/表时展开） -->
      <div
        v-if="showInfoPanel"
        class="sidebar-right"
        :style="{ width: rightWidth + 'px' }"
      >
        <InfoPanel
          v-if="selectedInfoType"
          :type="selectedInfoType"
          :data="selectedInfoData"
          @close="closeInfoPanel"
        />
      </div>
    </div>

    <!-- 全局状态栏：连接状态 / 当前库表 / 未保存提示 -->
    <StatusBar
      :current-connection="currentConnection"
      :current-database="browserStore.currentDatabase"
      :current-table="selectedTable"
      :has-unsaved="hasUnsaved"
    />

    <!-- 连接表单弹窗 -->
    <div v-if="showConnectionForm" class="modal-overlay" role="presentation">
      <div class="modal-content modal-connection" role="dialog" aria-modal="true">
        <ConnectionForm
          :edit-connection="editingConnection"
          @success="onConnectionSuccess"
          @cancel="showConnectionForm = false; editingConnection = undefined"
        />
      </div>
    </div>

    <!-- 统一右键菜单：表 / 数据库 / 已保存连接 / 活跃连接（条目由 contextMenuEntries 按当前上下文生成） -->
    <ContextMenu
      :show="contextMenuActive"
      :x="contextMenuPos.x"
      :y="contextMenuPos.y"
      :entries="contextMenuEntries"
      @select="onContextMenuSelect"
      @close="hideAllContextMenus"
    />

    <!-- 关于弹窗 -->
    <div v-if="showAbout" class="modal-overlay" role="presentation">
      <div class="modal-content modal-about" role="dialog" aria-modal="true">
        <AboutDialog @close="showAbout = false" />
      </div>
    </div>

    <!-- 更新弹窗：版本对比 + 更新说明 + 下载进度（自动安装后重启） -->
    <div
      v-if="updaterStore.showUpdateDialog && updaterStore.availableVersion"
      class="modal-overlay"
      role="presentation"
    >
      <div class="modal-content modal-update" role="dialog" aria-modal="true">
        <UpdateDialog @close="updaterStore.showUpdateDialog = false" />
      </div>
    </div>

    <!-- AI 助手设置（V3-2.1） -->
    <div v-if="showAiSettings" class="modal-overlay" role="presentation">
      <div class="modal-content modal-about" role="dialog" aria-modal="true">
        <AiSettingsDialog @close="showAiSettings = false" />
      </div>
    </div>

    <!-- Schema 对比弹窗 -->
    <div v-if="showSchemaDiff" class="modal-overlay" role="presentation">
      <div class="modal-content modal-large" role="dialog" aria-modal="true">
        <component
          :is="FeatureUi.SchemaDiff"
          v-if="FeatureUi.SchemaDiff"
          :connections="activeConnections"
          :initial-connection-id="currentConnection?.id"
          :initial-database="browserStore.currentDatabase"
          @close="showSchemaDiff = false"
        />
      </div>
    </div>

    <!-- 数据血缘分析已移除（决策 D6）：组件、store、后端命令一并删除 -->

    <!-- 实例监控与审计弹窗 -->
    <div v-if="showMonitor" class="modal-overlay" role="presentation">
      <div class="modal-content modal-large" role="dialog" aria-modal="true">
        <component
          :is="FeatureUi.MonitorPanel"
          v-if="FeatureUi.MonitorPanel"
          :connections="activeConnections"
          :initial-connection-id="currentConnection?.id"
          @close="showMonitor = false"
        />
      </div>
    </div>

    <!-- 备份还原弹窗 -->
    <div v-if="showBackup" class="modal-overlay" role="presentation">
      <div class="modal-content modal-backup" role="dialog" aria-modal="true">
        <component
          :is="FeatureUi.BackupDialog"
          v-if="FeatureUi.BackupDialog"
          @close="showBackup = false"
          @restored="onDatabaseRestored"
        />
      </div>
    </div>

    <!-- 导入 SQL 进度弹窗：导入结束前即可看到逐条语句的执行结果 -->
    <div v-if="importTask" class="modal-overlay">
      <div class="modal-content modal-import" role="dialog" aria-modal="true">
        <ImportProgressDialog
          :file-name="importTask.fileName"
          :database="importTask.database"
          :bytes="importTask.bytes"
          :total="importTask.total"
          :lines="importTask.lines"
          :done="importTask.done"
          :success="importTask.success"
          :error="importTask.error"
          @close="importTask = null"
        />
      </div>
    </div>

    <!-- 全局执行历史（跨标签页） -->
    <HistoryDialog
      :open="showHistory"
      :active-connections="activeConnections"
      @close="showHistory = false"
      @rerun="rerunHistory"
    />

    <!-- 跨库全局搜索弹窗 -->
    <div v-if="showGlobalSearch" class="modal-overlay" role="presentation">
      <div class="modal-content modal-large" role="dialog" aria-modal="true">
        <component
          :is="FeatureUi.GlobalSearchDialog"
          v-if="FeatureUi.GlobalSearchDialog"
          :initial-connection-id="currentConnection?.id"
          :initial-database="browserStore.currentDatabase"
          @open-table="handleGlobalSearchOpenTable"
          @close="showGlobalSearch = false"
        />
      </div>
    </div>

    <!-- 表格设计器弹窗 -->
    <div v-if="showTableDesigner" class="modal-overlay">
      <div class="modal-content modal-large modal-designer" role="dialog" aria-modal="true">
        <TableDesigner
          :connection-id="tableDesignerData.connectionId"
          :database="tableDesignerData.database"
          :table-name="tableDesignerData.tableName"
          :is-new-table="!tableDesignerData.tableName"
          @close="showTableDesigner = false"
          @saved="onTableDesignerSaved"
        />
      </div>
    </div>

    <!-- 数据库设计器弹窗 -->
    <div v-if="showDatabaseDesigner" class="modal-overlay">
      <div class="modal-content" role="dialog" aria-modal="true">
        <DatabaseDesigner
          :connection-id="databaseDesignerData.connectionId"
          :database="databaseDesignerData.database"
          :is-new-database="databaseDesignerData.isNewDatabase"
          @close="showDatabaseDesigner = false"
          @saved="onDatabaseDesignerSaved"
        />
      </div>
    </div>

    <!-- Toast 通知 -->
    <ToastNotification ref="toastRef" />

    <!-- 危险操作二次确认弹框 -->
    <ConfirmDialog />

    <!-- 命令面板 Ctrl+K -->
    <CommandPalette />
  </div>
</template>

<script setup lang="ts">
import { ref, computed, reactive, onMounted, onUnmounted, watch } from 'vue'
import { quoteIdentifier } from '@/utils/sql'
import { capabilitiesOf } from '@/utils/driver'
import { t, toggleLocale, locale } from '@/i18n'
import { invoke } from '@tauri-apps/api/core'
import { listen, type UnlistenFn } from '@tauri-apps/api/event'
import { getCurrentWebview } from '@tauri-apps/api/webview'
import { isSqlFilePath } from '@/utils/sqlFile'
import { useConnectionStore, type ConnectionStatus, type SshConfig } from '@/stores/connection'
import { useSavedConnectionsStore, type SavedConnection } from '@/stores/savedConnections'
import { useDataBrowserStore, type DatabaseObject } from '@/stores/dataBrowser'
import { useThemeStore } from '@/stores/theme'
import HeaderToolbar from '@/components/layout/HeaderToolbar.vue'
import MainContent from '@/components/layout/MainContent.vue'
import ConnectionTree from '@/components/sidebar/ConnectionTree.vue'
import ConnectionForm from '@/components/ConnectionForm.vue'
import InfoPanel from '@/components/InfoPanel.vue'
import TableDesigner from '@/components/TableDesigner.vue'
import DatabaseDesigner from '@/components/DatabaseDesigner.vue'
import AboutDialog from '@/components/AboutDialog.vue'
import UpdateDialog from '@/components/UpdateDialog.vue'
import { useUpdaterStore } from '@/stores/updater'
import AiSettingsDialog from '@/components/AiSettingsDialog.vue'
import ToastNotification from '@/components/ui/Toast.vue'
import ConfirmDialog from '@/components/ui/ConfirmDialog.vue'
import CommandPalette from '@/components/CommandPalette.vue'
import HistoryDialog from '@/components/HistoryDialog.vue'
import type { QueryHistoryEntry } from '@/stores/queryLibrary'
import ImportProgressDialog from '@/components/ImportProgressDialog.vue'
import { FeatureUi } from '@/utils/features'
import { splitDatabaseKey } from '@/utils/databaseKey'
import { useCommandRegistryStore } from '@/stores/commandRegistry'
import { useToast } from '@/composables/useToast'
import { confirmDanger } from '@/composables/useConfirm'
import { hasUnsavedSources } from '@/composables/useUnsavedGuard'
import { useBreakpoints } from '@/composables/useBreakpoints'
import ContextMenu, { type MenuEntry } from '@/components/ui/ContextMenu.vue'
import StatusBar from '@/components/layout/StatusBar.vue'
import {
  Database,
  X,
  Plus,
  Eye,
  Settings,
  RefreshCw,
  Download,
  Upload,
  Copy,
  Trash2,
  Eraser,
  Plug,
} from '@/components/icons'

const store = useConnectionStore()
const savedStore = useSavedConnectionsStore()
const browserStore = useDataBrowserStore()
const themeStore = useThemeStore()
const registry = useCommandRegistryStore()
const mainContentRef = ref<InstanceType<typeof MainContent> | null>(null)
const toastRef = ref<InstanceType<typeof ToastNotification> | null>(null)

// 响应式断点
const { isMobile, isSmallScreen, isDesktop } = useBreakpoints()

// 响应式面板状态
const sidebarOpen = ref(false)
// 信息面板默认收起（DBX 风格：选中连接/库/表时才出现）
const infoPanelOpen = ref(false)
// 面板渲染条件：有选中对象且未被用户收起
const showInfoPanel = computed(() => infoPanelOpen.value && !!selectedInfoType.value)

// 监听断点变化
watch(isDesktop, (desktop) => {
  if (desktop) {
    sidebarOpen.value = false
    // 桌面端保留用户当前的面板开合意图，不做强制切换
  }
}, { immediate: true })

watch(isSmallScreen, (small) => {
  if (small && !isMobile.value) {
    sidebarOpen.value = false
    infoPanelOpen.value = false
  }
}, { immediate: true })

watch(isMobile, (mobile) => {
  if (mobile) {
    sidebarOpen.value = false
    infoPanelOpen.value = false
  }
}, { immediate: true })

// Toast 通知
const { setToastRef, success: showToast, error: showError, info: showInfo } = useToast()
onMounted(() => {
  if (toastRef.value) {
    setToastRef(toastRef.value)
  }
})

// 表右键菜单
const tableContextMenu = ref({
  show: false,
  x: 0,
  y: 0,
  connectionId: '',
  database: '',
  tableName: '',
  // 中间面板多选时包含全部选中表；左侧连接树右键只有一项
  tableNames: [] as string[]
})

// 数据库右键菜单
const databaseContextMenu = ref({
  show: false,
  x: 0,
  y: 0,
  connectionId: '',
  database: '',
  isOpened: false
})

/** 数据库节点所在连接的驱动能力：PG 下数据库节点的「编辑」= 新建 Schema */
const databaseNodeCaps = computed(() => {
  const driver = store.activeConnections.find(c => c.id === databaseContextMenu.value.connectionId)?.driver
  return capabilitiesOf(driver)
})
const isSchemaDatabaseNode = computed(() => databaseNodeCaps.value.databaseDesignerMode === 'schema')

// 已保存连接右键菜单
const savedConnectionContextMenu = ref({
  show: false,
  x: 0,
  y: 0,
  connectionId: '',
  connectionName: ''
})

// 活跃连接右键菜单
const activeConnectionContextMenu = ref({
  show: false,
  x: 0,
  y: 0,
  connectionId: '',
  connectionName: '',
  driver: 'mysql'
})

// 监听点击关闭菜单（排除右键菜单自身）
function handleDocumentClick(e: MouseEvent) {
  const target = e.target as HTMLElement
  // 如果点击的不是右键菜单内部，则关闭菜单
  if (!target.closest('.context-menu')) {
    hideAllContextMenus()
  }
}

// ========== 统一右键菜单：按当前上下文生成条目，动作仍分发给各 handle*Menu ==========
const contextMenuActive = computed(() =>
  tableContextMenu.value.show ||
  databaseContextMenu.value.show ||
  savedConnectionContextMenu.value.show ||
  activeConnectionContextMenu.value.show
)

const contextMenuPos = computed(() => {
  const active = [
    tableContextMenu.value,
    databaseContextMenu.value,
    savedConnectionContextMenu.value,
    activeConnectionContextMenu.value,
  ].find(menu => menu.show)
  return { x: active?.x ?? 0, y: active?.y ?? 0 }
})

const contextMenuEntries = computed<MenuEntry[]>(() => {
  if (tableContextMenu.value.show) {
    const menu = tableContextMenu.value
    // 多选时仅提供批量删除，避免单表操作含义不明
    if (menu.tableNames.length > 1) {
      return [{
        key: 'delete-table',
        label: t('app.deleteSelectedTables', { count: menu.tableNames.length }),
        danger: true,
        icon: Trash2,
      }]
    }
    return [
      { key: 'view-data', label: t('app.viewData'), icon: Eye },
      { key: 'design-table', label: t('app.designTable'), icon: Settings },
      { key: 'refresh-tables', label: t('common.refresh'), icon: RefreshCw },
      { divider: true },
      { key: 'export', label: t('app.exportData'), icon: Download },
      { key: 'import', label: t('app.importData'), icon: Upload },
      { divider: true },
      { key: 'copy-name', label: t('app.copyName'), icon: Copy },
      { key: 'copy-table', label: t('app.copyTable'), icon: Copy },
      { key: 'clear-table', label: t('app.clearTable'), icon: Eraser },
      { key: 'truncate-table', label: t('app.truncateTable'), icon: Trash2 },
      { key: 'delete-table', label: t('app.deleteTable'), danger: true, icon: Trash2 },
    ]
  }
  if (databaseContextMenu.value.show) {
    return [
      databaseContextMenu.value.isOpened
        ? { key: 'close', label: t('app.closeDatabase'), icon: X }
        : { key: 'open', label: t('app.openDatabase'), icon: Database },
      { divider: true },
      {
        key: 'edit',
        label: isSchemaDatabaseNode.value ? t('databaseDesigner.newSchema') : t('app.editDatabase'),
        icon: Settings,
      },
      { key: 'new-table', label: t('app.newTable'), icon: Plus },
      { key: 'refresh', label: t('common.refresh'), icon: RefreshCw },
      { divider: true },
      { key: 'export-sql', label: t('app.exportSql'), icon: Download },
      { key: 'import-sql', label: t('app.importSql'), icon: Upload },
      { divider: true },
      { key: 'delete', label: t('app.deleteDatabase'), danger: true, icon: Trash2 },
    ]
  }
  if (savedConnectionContextMenu.value.show) {
    return [
      { key: 'open', label: t('app.openConnection'), icon: Plug },
      { key: 'edit', label: t('app.editConnection'), icon: Settings },
      { divider: true },
      { key: 'delete', label: t('app.deleteConnection'), danger: true, icon: Trash2 },
    ]
  }
  // 活跃连接：断开 + 非 PG 驱动提供新建数据库
  const entries: MenuEntry[] = [{ key: 'disconnect', label: t('app.disconnect'), danger: true, icon: X }]
  if (activeConnectionContextMenu.value.driver !== 'postgres') {
    entries.push({ divider: true }, { key: 'new-database', label: t('app.newDatabase'), icon: Plus })
  }
  return entries
})

function onContextMenuSelect(key: string) {
  if (tableContextMenu.value.show) handleTableMenu(key)
  else if (databaseContextMenu.value.show) handleDatabaseMenu(key)
  else if (savedConnectionContextMenu.value.show) handleSavedConnectionMenu(key)
  else if (activeConnectionContextMenu.value.show) handleActiveConnectionMenu(key)
}

function hideAllContextMenus() {
  tableContextMenu.value.show = false
  databaseContextMenu.value.show = false
  savedConnectionContextMenu.value.show = false
  activeConnectionContextMenu.value.show = false
}

const showConnectionForm = ref(false)
const editingConnection = ref<SavedConnection | undefined>(undefined)
const selectedDatabase = ref('')
const selectedTable = ref('')
const viewingTableStructure = ref('')
const currentView = ref<'data' | 'sql'>('data')
const activeTool = ref<'connection' | 'query'>('connection')

// 状态栏：是否存在未保存内容（dirtySources 为 reactive Set，computed 可追踪变化）
const hasUnsaved = computed(() => hasUnsavedSources())

// 表格设计器
const showTableDesigner = ref(false)
const tableDesignerData = ref({
  connectionId: '',
  database: '',
  tableName: ''
})

// Schema 对比
const showSchemaDiff = ref(false)

// 实例监控与审计
const showMonitor = ref(false)

// 备份还原
const showBackup = ref(false)

// 导入 SQL 实时流水
interface ImportLogLine {
  no?: number | null
  level: 'success' | 'error' | 'warn'
  text: string
  elapsedMs?: number | null
}
interface ImportTaskState {
  id: string
  fileName: string
  database: string
  connectionId: string
  bytes: number
  total: number
  lines: ImportLogLine[]
  done: boolean
  success: boolean
  error: string
}
const importTask = ref<ImportTaskState | null>(null)
let importUnlisten: UnlistenFn | null = null
// 流水最多保留的行数，避免超大脚本把内存吃满
const IMPORT_LOG_LIMIT = 2000

// 跨库全局搜索
const showGlobalSearch = ref(false)

// 全局执行历史
const showHistory = ref(false)

/** 从历史重跑：优先复用仍打开的连接；连接已关则按保存的连接重连后再执行 */
async function rerunHistory(entry: QueryHistoryEntry) {
  showHistory.value = false

  const active = activeConnections.value.find(conn => conn.id === entry.connectionId)
  if (active) {
    mainContentRef.value?.openSqlWithContent(
      entry.sql,
      t('history.rerunTitle'),
      active.id,
      entry.params,
      true,
      entry.database,
    )
    return
  }

  // 会话 id 会随重连变化，按「名字 + 地址」在保存的连接里找回目标
  const saved = savedStore.savedConnections.find(
    conn =>
      (entry.connectionId && conn.id === entry.connectionId) ||
      (entry.connectionName &&
        conn.name === entry.connectionName &&
        conn.host === entry.connectionHost &&
        conn.port === entry.connectionPort),
  )

  if (!saved) {
    // 找不到连接：只把 SQL 放进编辑器，不自动执行，避免打到别的库上
    mainContentRef.value?.openSqlWithContent(entry.sql, t('history.rerunTitle'))
    showError(t('history.rerunUnavailable'))
    return
  }

  await openSavedConnection(saved)
  const connected = activeConnections.value.find(
    conn => conn.name === saved.name && conn.host === saved.host && conn.port === saved.port,
  )
  if (!connected) {
    // 需要用户补密码等情况：连接表单已经弹出，SQL 先落到查询页但不执行
    mainContentRef.value?.openSqlWithContent(entry.sql, t('history.rerunTitle'))
    showError(t('history.rerunNeedsConnection'))
    return
  }
  mainContentRef.value?.openSqlWithContent(
    entry.sql,
    t('history.rerunTitle'),
    connected.id,
    entry.params,
    true,
    entry.database,
  )
}

// 关于
const showAbout = ref(false)
// AI 助手设置（V3-2.1）
const showAiSettings = ref(false)

// 应用内更新：启动后延迟静默检查，发现新版本弹顶部横幅
const updaterStore = useUpdaterStore()
/** 「稍后」= 本次会话不再提醒该版本；打开更新弹窗时也隐藏横幅避免重叠 */
const updateBannerVisible = computed(
  () =>
    !!updaterStore.availableVersion &&
    updaterStore.availableVersion !== updaterStore.dismissedVersion &&
    !updaterStore.showUpdateDialog,
)

const UPDATE_AUTO_CHECK_DELAY_MS = 3500

// 功能入口：直接打开对应界面
function handleOpenSchemaDiff() {
  showSchemaDiff.value = true
}

function handleOpenErDiagram() {
  if (!selectedDatabase.value) {
    showError(t('erDiagram.needsDatabase'))
    return
  }
  mainContentRef.value?.openErDiagramTab(selectedDatabase.value)
}

function handleOpenMonitor() {
  showMonitor.value = true
}

function handleOpenBackup() {
  showBackup.value = true
}

function handleOpenGlobalSearch() {
  showGlobalSearch.value = true
}

/** 全局搜索结果跳转：关闭弹窗并打开对应表 */
function handleGlobalSearchOpenTable(connectionId: string, database: string, table: string) {
  showGlobalSearch.value = false
  openTable(connectionId, database, table)
}

// 数据库设计器
const showDatabaseDesigner = ref(false)
const databaseDesignerData = ref({
  connectionId: '',
  database: '',
  isNewDatabase: false
})

// 是否有弹层打开：用于隐藏背景区域的滚动条，避免其残影绘制在遮罩之上
const hasOpenModal = computed(() =>
  showConnectionForm.value ||
  showSchemaDiff.value ||
  showMonitor.value ||
  showBackup.value ||
  showGlobalSearch.value ||
  showAbout.value ||
  showTableDesigner.value ||
  showDatabaseDesigner.value
)

/** 打开「新建数据库」设计器（侧边栏 + 连接右键菜单共用） */
function handleNewDatabase(connectionId: string) {
  databaseDesignerData.value = { connectionId, database: '', isNewDatabase: true }
  showDatabaseDesigner.value = true
}

// 三栏宽度
const leftWidth = ref(280)
const rightWidth = ref(280)
const middleWidth = computed(() => {
  // 中间区域宽度 = 总宽度 - 左 - 右
  return Math.max(400, window.innerWidth - leftWidth.value - rightWidth.value - 12) // 两个 resizer 各 6px
})

// 右侧信息面板状态
const selectedInfoType = ref<'connection' | 'database' | 'table' | null>(null)
const selectedInfoData = ref<{
  connectionId?: string
  connectionName?: string
  database?: string
  tableName?: string
}>({})

// 拖拽调整
let resizing: 'left' | 'right' | null = null
let startX = 0
let startLeftWidth = 0
let startRightWidth = 0

function startResize(side: 'left' | 'right', e: MouseEvent) {
  e.preventDefault()
  resizing = side
  startX = e.clientX
  startLeftWidth = leftWidth.value
  startRightWidth = rightWidth.value

  // 拖拽分隔条期间禁止文本选中，避免误选左右内容
  document.body.style.userSelect = 'none'
  document.body.style.webkitUserSelect = 'none'

  document.addEventListener('mousemove', onResize)
  document.addEventListener('mouseup', stopResize)
}

function onResize(e: MouseEvent) {
  if (!resizing) return

  e.preventDefault()

  const delta = e.clientX - startX
  
  if (resizing === 'left') {
    leftWidth.value = Math.max(200, Math.min(500, startLeftWidth + delta))
  } else if (resizing === 'right') {
    const newRightWidth = startRightWidth - delta
    rightWidth.value = Math.max(200, Math.min(800, newRightWidth))
  }
}

function stopResize() {
  resizing = null
  document.body.style.userSelect = ''
  document.body.style.webkitUserSelect = ''
  document.removeEventListener('mousemove', onResize)
  document.removeEventListener('mouseup', stopResize)
}

// 活跃连接列表
const activeConnections = computed(() => store.activeConnections)
// 当前选中的连接
const currentConnection = computed(() => store.currentConnection)
// 统一连接列表：已保存（离线）与活跃连接合并展示，按名称排序保证位置稳定
type ConnectionTreeItem =
  | { type: 'saved'; key: string; name: string; host: string; port: number; saved: SavedConnection }
  | { type: 'active'; key: string; name: string; host: string; port: number; active: ConnectionStatus }

const connectionTree = computed<ConnectionTreeItem[]>(() => {
  const items: ConnectionTreeItem[] = []
  // 以「名称 + 主机 + 端口 + 驱动」作为同一连接的身份，
  // 只用名称去重会把不同服务器上的同名连接误判成同一条而隐藏掉
  const identity = (c: { name: string; host: string; port: number; driver?: string }) =>
    `${c.name}|${c.host}|${c.port}|${c.driver ?? 'mysql'}`
  const activeKeys = new Set(activeConnections.value.map(identity))
  // 已保存但尚未活跃的连接（离线）
  for (const s of savedStore.savedConnections) {
    if (!activeKeys.has(identity(s))) {
      items.push({ type: 'saved', key: s.id, name: s.name, host: s.host, port: s.port, saved: s })
    }
  }
  // 活跃连接
  for (const a of activeConnections.value) {
    items.push({ type: 'active', key: a.id, name: a.name, host: a.host, port: a.port, active: a })
  }
  return items.sort((x, y) => x.name.localeCompare(y.name))
})

// 每个连接的数据库列表（按connectionId分组）
const connectionDatabases = reactive<Record<string, DatabaseObject[]>>({})
const connectionDatabaseTables = reactive<Record<string, Record<string, DatabaseObject[]>>>({})

// 展开状态
const expandedConnections = reactive<Set<string>>(new Set())
const expandedDatabases = reactive<Set<string>>(new Set())
const expandedCategories = reactive<Set<string>>(new Set())

// 活跃数据库（已打开的数据库）
const activeDatabases = reactive<Set<string>>(new Set())

// 切换连接展开
function toggleConnection(connectionId: string) {
  if (expandedConnections.has(connectionId)) {
    expandedConnections.delete(connectionId)
  } else {
    expandedConnections.add(connectionId)
    // 展开时加载数据库
    loadConnectionDatabases(connectionId)
  }
}

// 切换到指定连接
async function switchToConnection(conn: { id: string; name: string; host: string; port: number }) {
  const changed = store.currentConnection?.id !== conn.id
  store.switchConnection(conn.id)
  // 侧栏的库选择属于上一条连接，切连接后必须清掉，
  // 否则编辑器/控制台会沿用旧库名，把语句发到错误的库
  if (changed) browserStore.currentDatabase = ''
}

// 打开已保存的连接
async function openSavedConnection(savedConn: SavedConnection) {
  // 检查是否已存在同名连接
  const existing = activeConnections.value.find(c =>
    c.name === savedConn.name &&
    c.host === savedConn.host &&
    c.port === savedConn.port &&
    (c.driver ?? 'mysql') === (savedConn.driver ?? 'mysql')
  )

  if (existing) {
    // 切换到已存在的连接并展开
    switchToConnection(existing)
    expandedConnections.add(existing.id)
    return
  }

  // SQLite 本地文件连接无凭据：跳过取密码步骤直接建连，
  // 否则 getPassword 返回空会误入「补密码」表单，双击连接表现为打开编辑弹层
  const password = (savedConn.driver ?? 'mysql') === 'sqlite'
    ? ''
    : await savedStore.getPassword(savedConn.id)

  if (!password && (savedConn.driver ?? 'mysql') !== 'sqlite') {
    // 没有保存密码，需要重新输入；带上已保存的连接信息回填表单
    editingConnection.value = savedConn
    showConnectionForm.value = true
    return
  }

  // 组装 SSH 隧道配置；密码认证缺少已保存的 SSH 密码时回到表单重新输入
  let sshConfig: SshConfig | undefined
  if (savedConn.sshEnabled) {
    const authType = savedConn.sshAuthType ?? 'password'
    let sshSecret: string | null = null

    if (authType === 'password' || savedConn.hasSshSecret) {
      sshSecret = await savedStore.getSshSecret(savedConn.id)
    }
    if (authType === 'password' && !sshSecret) {
      editingConnection.value = savedConn
      showConnectionForm.value = true
      return
    }

    sshConfig = {
      host: savedConn.sshHost || '',
      port: savedConn.sshPort ?? 22,
      username: savedConn.sshUsername || '',
      auth_type: authType,
      password: authType === 'password' ? sshSecret || undefined : undefined,
      private_key_path: authType === 'private-key' ? savedConn.sshPrivateKeyPath : undefined,
      passphrase: authType === 'private-key' ? sshSecret || undefined : undefined,
    }
  }

  // 创建新连接
  try {
    const newConn = await store.createConnection({
      id: `conn_${Date.now()}`,
      name: savedConn.name,
      driver: savedConn.driver ?? 'mysql',
      host: savedConn.host,
      port: savedConn.port,
      database: savedConn.database || '',
      username: savedConn.username,
      password: password ?? '',
      safety_mode: savedConn.safetyMode ?? 'off',
      ssl_config: {
        mode: savedConn.sslMode ?? 'preferred',
        ca_path: savedConn.sslCaPath || undefined,
        cert_path: savedConn.sslCertPath || undefined,
        key_path: savedConn.sslKeyPath || undefined,
      },
      pool_config: {
        max_connections: 10,
        min_connections: 2,
        connect_timeout: 10,
        idle_timeout: 300,
        max_lifetime: 1800,
        heartbeat_interval: 30,
      },
    }, sshConfig)
    // 连接成功后自动展开数据库树
    expandedConnections.add(newConn.id)
    // 加载该连接的数据库列表
    await loadConnectionDatabases(newConn.id)
  } catch (e) {
    console.error('Connection failed:', e)
    showError(t('app.connectFailed', { error: String(e) }))
  }
}

// 断开指定连接
async function disconnectConnection(connectionId: string) {
  try {
    // 等待每个脏 Tab 的决定；用户取消保存/关闭时中止断连，避免未保存修改丢失或保存到其他连接。
    if (mainContentRef.value?.closeConnectionTabs) {
      const allowed = await mainContentRef.value.closeConnectionTabs(connectionId)
      if (allowed === false) return
    }

    await store.disconnect(connectionId)
    // 清理该连接的相关状态
    delete connectionDatabases[connectionId]
    delete connectionDatabaseTables[connectionId]
    expandedConnections.delete(connectionId)

    // 清理所有包含该连接ID的展开状态
    for (const key of expandedDatabases) {
      if (key.startsWith(connectionId)) expandedDatabases.delete(key)
    }
    for (const key of expandedCategories) {
      if (key.startsWith(connectionId)) expandedCategories.delete(key)
    }

    selectedDatabase.value = ''
    selectedTable.value = ''
    viewingTableStructure.value = ''
    // 右侧信息面板若显示该连接相关对象，同步关闭
    if (selectedInfoData.value.connectionId === connectionId) {
      closeInfoPanel()
    }
    activeTool.value = 'connection'
    currentView.value = 'data'
  } catch (e) {
    console.error('Failed to disconnect:', e)
    showError(t('app.disconnectFailed', { error: String(e) }))
  }
}

// 加载连接的数据库列表，force=true 时忽略缓存强制重新拉取
async function loadConnectionDatabases(connectionId: string, force = false): Promise<boolean> {
  if (!force && connectionDatabases[connectionId]) return true // 已加载

  try {
    const result = await browserStore.loadObjectTree(connectionId)
    connectionDatabases[connectionId] = result
    // 只清理已被删除的数据库的展开状态，保留仍然存在的数据库
    const prefix = connectionId + '.'
    const names = result.filter(obj => obj.object_type === 'Database').map(obj => obj.name)
    const stillExists = (key: string) =>
      names.some(name => key === prefix + name || key.startsWith(prefix + name + '.'))
    for (const key of Array.from(expandedDatabases)) {
      if (key.startsWith(prefix) && !stillExists(key)) expandedDatabases.delete(key)
    }
    for (const key of Array.from(expandedCategories)) {
      if (key.startsWith(prefix) && !stillExists(key)) expandedCategories.delete(key)
    }
    for (const key of Array.from(activeDatabases)) {
      if (key.startsWith(prefix) && !stillExists(key)) activeDatabases.delete(key)
    }
    return true
  } catch (e) {
    console.error('Failed to load databases:', e)
    return false
  }
}

// 双击/右键打开数据库（展开并选中）：始终同步选中态、切到所属连接并确保表列表已加载
async function openDatabase(connectionId: string, dbName: string) {
  const key = `${connectionId}.${dbName}`
  activeDatabases.add(key)
  expandedDatabases.add(key)
  // 设置selectedDatabase，让中间panel显示表列表
  selectedDatabase.value = key
  // 选中的库可能来自另一条已打开连接，切换当前连接保证后续查询/状态栏一致
  const conn = store.activeConnections.find(c => c.id === connectionId)
  if (conn) await switchToConnection(conn)
  // 选中数据库（显示信息并加载该库表列表）
  await selectDatabase(connectionId, dbName)
}

// 折叠/展开已打开的数据库分类树（不关闭数据库，仅收起侧栏子分类）
function toggleDatabaseExpand(connectionId: string, dbName: string) {
  const key = `${connectionId}.${dbName}`
  if (expandedDatabases.has(key)) {
    expandedDatabases.delete(key)
  } else {
    expandedDatabases.add(key)
  }
}

// 关闭数据库（收起）；若用户取消未保存标签的关闭，则保留数据库展开状态。
async function closeDatabase(connectionId: string, dbName: string) {
  if (mainContentRef.value?.closeDatabaseTabs) {
    const allowed = await mainContentRef.value.closeDatabaseTabs(connectionId, dbName)
    if (allowed === false) return
  }

  const key = `${connectionId}.${dbName}`
  activeDatabases.delete(key)
  expandedDatabases.delete(key)
  for (const catKey of expandedCategories) {
    if (catKey.startsWith(key)) expandedCategories.delete(catKey)
  }
  if (selectedDatabase.value === key) selectedDatabase.value = ''
  if (
    (selectedInfoType.value === 'database' || selectedInfoType.value === 'table') &&
    selectedInfoData.value.connectionId === connectionId &&
    selectedInfoData.value.database === dbName
  ) {
    closeInfoPanel()
  }
}

// 切换分类展开
function toggleCategory(connectionId: string, dbName: string, categoryType: string) {
  const key = `${connectionId}.${dbName}.${categoryType}`
  if (expandedCategories.has(key)) {
    expandedCategories.delete(key)
  } else {
    expandedCategories.add(key)
  }
}

// 处理数据库双击：始终重新选中并确保表列表已加载（已打开的库双击也应能切回中间面板）
async function handleDatabaseDblClick(connectionId: string, dbName: string) {
  await openDatabase(connectionId, dbName)
}

const pendingDatabaseTableLoads = new Map<string, Promise<void>>()
// 表列表请求代次：强制刷新后，较早发出的慢请求不得覆盖新结果
const databaseTableLoadSeq = new Map<string, number>()

// 加载数据库表列表
async function loadDatabaseTables(connectionId: string, dbName: string, force = false) {
  if (!connectionDatabaseTables[connectionId]) {
    connectionDatabaseTables[connectionId] = {}
  }
  if (!force && connectionDatabaseTables[connectionId][dbName]) return // 已加载

  const key = `${connectionId}.${dbName}`
  if (!force) {
    const pending = pendingDatabaseTableLoads.get(key)
    if (pending) return pending
  }

  const seq = (databaseTableLoadSeq.get(key) ?? 0) + 1
  databaseTableLoadSeq.set(key, seq)
  const task = (async () => {
    try {
      const result = await browserStore.loadObjectTree(connectionId, dbName)
      if (databaseTableLoadSeq.get(key) !== seq) return
      if (!connectionDatabaseTables[connectionId]) {
        connectionDatabaseTables[connectionId] = {}
      }
      connectionDatabaseTables[connectionId][dbName] = result
    } catch (e) {
      // 库打不开时（无权限、库已被删除等）必须可见，否则树里只会显示空分类
      console.error('Failed to load tables:', e)
      showError(`加载数据库 ${dbName} 失败：${e}`)
    }
  })()
  pendingDatabaseTableLoads.set(key, task)
  void task.finally(() => {
    if (pendingDatabaseTableLoads.get(key) === task) {
      pendingDatabaseTableLoads.delete(key)
    }
  })
  await task
}

// 单击选中连接 - 显示连接信息
function selectConnection(conn: { id: string; name: string; host: string; port: number; username?: string }) {
  selectedInfoType.value = 'connection'
  // 桌面端自动展开；窄屏由用户点顶部面板按钮显式打开，避免抽屉遮罩每次点击都弹出来
  if (isDesktop.value) infoPanelOpen.value = true
  selectedInfoData.value = {
    connectionId: conn.id,
    connectionName: conn.name,
  }
}

// 单击选中数据库 - 显示数据库信息；已打开的数据库同时切换中间面板表列表
async function selectDatabase(connectionId: string, dbName: string) {
  selectedInfoType.value = 'database'
  selectedInfoData.value = {
    connectionId,
    database: dbName,
  }
  // 确保信息面板打开（同 selectConnection：窄屏不自动展开）
  if (isDesktop.value) infoPanelOpen.value = true

  const key = `${connectionId}.${dbName}`
  if (activeDatabases.has(key)) {
    // 已打开的数据库：单击即切到中间面板并显示该库表列表
    const conn = store.activeConnections.find(c => c.id === connectionId)
    if (conn && currentConnection.value?.id !== connectionId) {
      await switchToConnection(conn)
    }
    selectedDatabase.value = key
  }

  // 更新当前数据库，供 SQL 编辑器使用
  browserStore.currentDatabase = dbName
  
  // 确保侧边栏表列表已加载（已缓存时 loadDatabaseTables 会立即返回）
  await loadDatabaseTables(connectionId, dbName)
}

// 单击选中表 - 显示表结构
function selectTable(connectionId: string, dbName: string, tableName: string) {
  selectedTable.value = `${connectionId}.${dbName}.${tableName}`
  selectedInfoType.value = 'table'
  if (isDesktop.value) infoPanelOpen.value = true
  selectedInfoData.value = {
    connectionId,
    database: dbName,
    tableName,
  }
  // 更新当前数据库，供 SQL 编辑器使用
  browserStore.currentDatabase = dbName
}

// 关闭信息面板
function closeInfoPanel() {
  selectedInfoType.value = null
  selectedInfoData.value = {}
  infoPanelOpen.value = false
}

/** 窄屏抽屉遮罩点击：关闭左侧连接树抽屉与右侧信息抽屉 */
function closeDrawers() {
  sidebarOpen.value = false
  if (infoPanelOpen.value) closeInfoPanel()
}

// 表 Tab 关闭后同步右侧信息面板：若右侧正显示该表，则关闭面板
function onTableTabClosed(tab: { connectionId: string; database: string; tableName: string }) {
  if (
    selectedInfoType.value === 'table' &&
    selectedInfoData.value.connectionId === tab.connectionId &&
    selectedInfoData.value.database === tab.database &&
    selectedInfoData.value.tableName === tab.tableName
  ) {
    closeInfoPanel()
  }
}

// 表格设计器保存后的回调
async function onTableDesignerSaved() {
  // 刷新表列表并更新缓存
  const { connectionId, database } = tableDesignerData.value
  const result = await browserStore.loadObjectTree(connectionId, database)
  if (!connectionDatabaseTables[connectionId]) {
    connectionDatabaseTables[connectionId] = {}
  }
  connectionDatabaseTables[connectionId][database] = result
}

// 数据库设计器保存后的回调
async function onDatabaseDesignerSaved(databaseName: string) {
  const { connectionId, database, isNewDatabase } = databaseDesignerData.value
  const driver = store.activeConnections.find(c => c.id === connectionId)?.driver ?? 'mysql'
  const caps = capabilitiesOf(driver)
  // 关闭弹窗
  showDatabaseDesigner.value = false
  if (caps.databaseDesignerMode === 'schema') {
    // PG：数据库节点上执行的其实是「在库内新建/重命名/删除 schema」。
    // 树上的 schema 依附于表名展示，没有独立节点，因此刷新目标库的对象树即可。
    delete connectionDatabaseTables[connectionId]?.[database]
    await loadConnectionDatabases(connectionId, true)
    if (database) {
      await loadDatabaseTables(connectionId, database, true).catch(() => undefined)
    }
    showToast(isNewDatabase
      ? t('databaseDesigner.schemaCreated', { name: databaseName, database })
      : t('databaseDesigner.schemaSaved', { name: databaseName, database }))
    return
  }
  // 强制刷新数据库列表，确保新建的库立即出现在侧边栏
  await loadConnectionDatabases(connectionId, true)
  // 如果是新建数据库，自动展开
  if (isNewDatabase) {
    delete connectionDatabaseTables[connectionId]?.[databaseName]
    await openDatabase(connectionId, databaseName)
  } else {
    // 编辑现有数据库：刷新右侧信息面板，显示最新字符集/排序规则
    if (selectedInfoType.value === 'database' && selectedInfoData.value.database === databaseName) {
      // 通过重新赋值触发 InfoPanel 的 watch 重新加载
      selectedInfoData.value = {
        connectionId,
        database: databaseName,
      }
    }
  }
  showToast(isNewDatabase
    ? t('app.databaseCreated', { name: databaseName })
    : t('app.databaseSaved'))
}

// 备份还原完成后刷新受影响的数据库
async function onDatabaseRestored(connectionId: string, database: string) {
  // 旧表可能已被还原脚本删除，关闭该库下的表 Tab；用户取消时保留标签并停止后续刷新。
  if (mainContentRef.value?.closeDatabaseTabs) {
    const allowed = await mainContentRef.value.closeDatabaseTabs(connectionId, database)
    if (allowed === false) return
  }
  delete connectionDatabaseTables[connectionId]?.[database]
  await loadConnectionDatabases(connectionId, true)
  await loadDatabaseTables(connectionId, database, true)
}

// 打开表（双击）
function openTable(connectionId: string, dbName: string, tableName: string) {
  selectedTable.value = `${connectionId}.${dbName}.${tableName}`
  // 更新当前数据库，供 SQL 编辑器使用
  browserStore.currentDatabase = dbName
  // 调用 MainContent 的 openTable 来管理 Tab
  if (mainContentRef.value?.openTable) {
    mainContentRef.value.openTable(connectionId, dbName, tableName)
  }
}

// 单击选中视图/存储过程/函数/触发器/事件：仅同步当前数据库
function selectObject(connectionId: string, dbName: string) {
  selectedDatabase.value = `${connectionId}.${dbName}`
  browserStore.currentDatabase = dbName
}

// 双击对象：读取创建语句并在新 SQL 标签页打开，可直接修改后执行
async function openObjectDefinition(connectionId: string, dbName: string, object: DatabaseObject) {
  try {
    browserStore.currentDatabase = dbName
    const definition = await invoke<string>('get_object_definition', {
      connectionId,
      database: dbName,
      schema: object.schema ?? null,
      name: object.name,
      objectType: object.object_type,
    })
    mainContentRef.value?.openSqlWithContent(definition, object.name, connectionId)
  } catch (e) {
    showError(`${object.name}: ${e}`)
  }
}

// 新建/编辑连接成功回调
function onConnectionSuccess() {
  showConnectionForm.value = false
  editingConnection.value = undefined
  activeTool.value = 'connection'
}

// 打开连接表单
function openConnectionForm() {
  activeTool.value = 'connection'
  editingConnection.value = undefined
  showConnectionForm.value = true
}

// 打开新的查询标签页
function openNewQueryTab() {
  if (!currentConnection.value) {
    showError(t('app.connectRequired'))
    return
  }
  // 调用 MainContent 组件的方法新建 SQL 查询 Tab
  mainContentRef.value?.newSqlQuery()
  // 关闭信息面板
  selectedInfoType.value = null
  selectedInfoData.value = {}
}

// 打开新的控制台标签页
function openNewConsoleTab() {
  if (!currentConnection.value) {
    showError(t('app.connectRequired'))
    return
  }
  // 调用 MainContent 组件的方法新建控制台 Tab
  mainContentRef.value?.newConsole()
  // 关闭信息面板
  selectedInfoType.value = null
  selectedInfoData.value = {}
}

// 从对象列表单击选择表
function onSelectTableFromObjects(tableName: string) {
  // selectedDatabase 格式: "connectionId.dbName"，连接 id 以键内为准
  const { connectionId, dbName } = splitDatabaseKey(selectedDatabase.value)
  if (!connectionId || !dbName) return
  selectTable(connectionId, dbName, tableName)
}

// 从对象列表双击打开表
function onOpenTableFromObjects(tableName: string) {
  const { connectionId, dbName } = splitDatabaseKey(selectedDatabase.value)
  if (!connectionId || !dbName) return
  mainContentRef.value?.openTable(connectionId, dbName, tableName)
}

// 显示表右键菜单
function showTableContextMenu(
  event: MouseEvent,
  connectionId: string,
  database: string,
  tableName: string,
  tableNames?: string[]
) {
  event.preventDefault()
  event.stopPropagation()

  tableContextMenu.value = {
    show: true,
    x: event.clientX,
    y: event.clientY,
    connectionId,
    database,
    tableName,
    // 未传多选列表（左侧连接树）时只作用于当前表
    tableNames: tableNames?.length ? tableNames : [tableName]
  }
}

// 显示数据库右键菜单
function showDatabaseContextMenu(event: MouseEvent, connectionId: string, database: string) {
  event.preventDefault()
  event.stopPropagation()

  const key = `${connectionId}.${database}`
  databaseContextMenu.value = {
    show: true,
    x: event.clientX,
    y: event.clientY,
    connectionId,
    database,
    isOpened: activeDatabases.has(key)
  }
}

// 显示已保存连接右键菜单
function showSavedConnectionContextMenu(event: MouseEvent, conn: SavedConnection) {
  event.preventDefault()
  event.stopPropagation()

  savedConnectionContextMenu.value = {
    show: true,
    x: event.clientX,
    y: event.clientY,
    connectionId: conn.id,
    connectionName: conn.name
  }
}

// 显示活跃连接右键菜单
function showActiveConnectionContextMenu(event: MouseEvent, conn: ConnectionStatus) {
  event.preventDefault()
  event.stopPropagation()

  activeConnectionContextMenu.value = {
    show: true,
    x: event.clientX,
    y: event.clientY,
    connectionId: conn.id,
    connectionName: conn.name,
    driver: conn.driver ?? 'mysql'
  }
}

// 处理活跃连接菜单操作
async function handleActiveConnectionMenu(action: string) {
  const { connectionId } = activeConnectionContextMenu.value
  if (!connectionId) return

  activeConnectionContextMenu.value.show = false

  if (action === 'disconnect') {
    await disconnectConnection(connectionId)
  } else if (action === 'new-database') {
    // 新建数据库：走数据库设计器（isNewDatabase = true）
    databaseDesignerData.value = { connectionId, database: '', isNewDatabase: true }
    showDatabaseDesigner.value = true
  }
}

// 处理已保存连接菜单操作
async function handleSavedConnectionMenu(action: string) {
  const { connectionId, connectionName } = savedConnectionContextMenu.value
  if (!connectionId) return
  
  savedConnectionContextMenu.value.show = false

  switch (action) {
    case 'open':
      const conn = savedStore.savedConnections.find(c => c.id === connectionId)
      if (conn) {
        await openSavedConnection(conn)
      }
      break
    case 'edit':
      const connToEdit = savedStore.savedConnections.find(c => c.id === connectionId)
      if (connToEdit) {
        editingConnection.value = connToEdit
        showConnectionForm.value = true
      }
      break
    case 'delete': {
      const confirmed = await confirmDanger({
        message: t('app.deleteConnectionConfirm', { name: connectionName }),
        confirmText: t('common.delete'),
      })
      if (!confirmed) break
      try {
        await savedStore.deleteConnection(connectionId)
        showToast(t('app.connectionDeleted'))
      } catch (e) {
        showError(t('app.deleteConnectionFailed', { error: String(e) }))
      }
      break
    }
  }
}

/**
 * 从文件导入 SQL：对话框先弹出，再流式接收后端 import-progress 事件，
 * 让用户在导入结束前就能看到每条语句的执行结果
 */
async function startImportSql(connectionId: string, database: string, filePath: string) {
  const taskId = `import-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`
  importTask.value = {
    id: taskId,
    fileName: filePath.split(/[\\/]/).pop() || filePath,
    database,
    connectionId,
    bytes: 0,
    total: 0,
    lines: [],
    done: false,
    success: false,
    error: '',
  }

  importUnlisten?.()
  importUnlisten = await listen<{
    taskId: string
    bytes: number
    total: number
    lines: ImportLogLine[]
    done: boolean
    success: boolean
  }>('import-progress', (event) => {
    const payload = event.payload
    const task = importTask.value
    if (!task || payload.taskId !== task.id) return
    task.bytes = payload.bytes
    task.total = payload.total
    if (payload.lines.length) {
      task.lines.push(...payload.lines)
      if (task.lines.length > IMPORT_LOG_LIMIT) {
        task.lines.splice(0, task.lines.length - IMPORT_LOG_LIMIT)
      }
    }
    if (payload.done) {
      task.done = true
      task.success = payload.success
    }
  })

  try {
    await browserStore.importSqlFile(connectionId, database, filePath, taskId)
    if (importTask.value) {
      importTask.value.done = true
      importTask.value.success = true
    }
    // 导入脚本可能重建表结构，关闭旧 Tab 并强制刷新表列表；用户取消保存时保留标签并停止刷新
    const allowed = await mainContentRef.value?.closeDatabaseTabs?.(connectionId, database)
    if (allowed === false) return
    delete connectionDatabaseTables[connectionId]?.[database]
    await loadConnectionDatabases(connectionId, true)
    await loadDatabaseTables(connectionId, database, true)
  } catch (e: unknown) {
    const errorMessage = String(e)
    // 用户取消不是错误；真正的失败保留在弹窗里，便于对照流水
    if (importTask.value) {
      importTask.value.done = true
      importTask.value.success = false
      importTask.value.error = errorMessage.includes('用户取消') ? '' : errorMessage
    }
  } finally {
    importUnlisten?.()
    importUnlisten = null
  }
}

// 处理数据库菜单操作
async function handleDatabaseMenu(action: string) {
  const { connectionId, database } = databaseContextMenu.value
  if (!connectionId || !database) {
    console.error('Missing connectionId or database')
    return
  }
  databaseContextMenu.value.show = false

  switch (action) {
    case 'open':
      // 打开数据库（加入活跃列表并展开、选中并加载表列表）
      await openDatabase(connectionId, database)
      break
    case 'close':
      // 关闭数据库（从活跃列表移除）
      closeDatabase(connectionId, database)
      break
    case 'edit':
      // PG 数据库节点：在库内新建 Schema（PG 的 schema 不是树上的独立节点）；
      // MySQL：打开数据库设计器编辑字符集/排序规则。
      databaseDesignerData.value = {
        connectionId,
        database,
        isNewDatabase: isSchemaDatabaseNode.value
      }
      showDatabaseDesigner.value = true
      break
    case 'new-table':
      // 打开新建表格设计器
      tableDesignerData.value = { connectionId, database, tableName: '' }
      showTableDesigner.value = true
      break
    case 'refresh':
      // 刷新数据库表列表
      try {
        await loadDatabaseTables(connectionId, database, true)
        showToast(t('app.refreshSuccess'))
      } catch (e) {
        console.error('Failed to refresh database:', e)
        showError(t('app.refreshFailed'))
      }
      break
    case 'delete': {
      const driver = store.activeConnections.find(c => c.id === connectionId)?.driver ?? 'mysql'
      const isSchemaDriver = capabilitiesOf(driver).databaseDesignerMode === 'schema'
      const connectionDatabase = store.activeConnections.find(c => c.id === connectionId)?.database ?? ''
      if (isSchemaDriver) {
        // PG 不允许删除当前连接打开的库（后端连接池正连着它）
        if (database === connectionDatabase) {
          showError(t('app.cannotDeleteCurrentDatabase', { name: database }))
          break
        }
        const confirmed = await confirmDanger({
          message: t('app.deletePgDatabaseConfirm', { name: database }),
          requireAcknowledge: true,
        })
        if (!confirmed) break
        try {
          // 需连接到其它库（连接配置库）才能删除目标库；WITH (FORCE) 断开残留会话
          await browserStore.executeSql(
            connectionId,
            connectionDatabase,
            `DROP DATABASE ${quoteIdentifier(database, driver)} WITH (FORCE)`
          )
        } catch (e) {
          showError(t('app.deleteDatabaseFailed', { error: String(e) }))
          break
        }
        // 数据库已删除，关闭残留表 Tab；若用户取消保存，保留标签但继续清理已不存在的库状态。
        await mainContentRef.value?.closeDatabaseTabs?.(connectionId, database)
        const key = `${connectionId}.${database}`
        expandedDatabases.delete(key)
        activeDatabases.delete(key)
        for (const catKey of Array.from(expandedCategories)) {
          if (catKey.startsWith(key + '.')) expandedCategories.delete(catKey)
        }
        delete connectionDatabaseTables[connectionId]?.[database]
        if (selectedDatabase.value === key) selectedDatabase.value = ''
        if (selectedInfoType.value === 'database' && selectedInfoData.value.database === database) {
          closeInfoPanel()
        }
        if (browserStore.currentDatabase === database) {
          browserStore.currentDatabase = ''
        }
        await loadConnectionDatabases(connectionId, true)
        showToast(t('app.deleteDatabaseSuccess', { name: database }))
        break
      }
      // 删除数据库
      const confirmed = await confirmDanger({
        message: t('app.deleteDatabaseConfirm', { name: database }),
        requireAcknowledge: true,
      })
      if (!confirmed) break
      try {
        await browserStore.executeSql(connectionId, database, `DROP DATABASE ${quoteIdentifier(database, driver)}`)
        const key = `${connectionId}.${database}`
        // 数据库已删除，等待用户处理残留表标签后再清理界面状态。
        await mainContentRef.value?.closeDatabaseTabs?.(connectionId, database)
        expandedDatabases.delete(key)
        activeDatabases.delete(key)
        for (const catKey of Array.from(expandedCategories)) {
          if (catKey.startsWith(key + '.')) expandedCategories.delete(catKey)
        }
        delete connectionDatabaseTables[connectionId]?.[database]
        if (selectedDatabase.value === key) selectedDatabase.value = ''
        if (selectedInfoType.value === 'database' && selectedInfoData.value.database === database) {
          closeInfoPanel()
        }
        if (browserStore.currentDatabase === database) {
          browserStore.currentDatabase = ''
        }
        // 重新加载数据库列表
        await loadConnectionDatabases(connectionId, true)
        showToast(t('app.deleteDatabaseSuccess', { name: database }))
      } catch (e: unknown) {
        showError(t('app.deleteDatabaseFailed', { error: String(e) }))
      }
      break
    }
    case 'export-sql':
      // 导出整库 SQL：让后端 mysqldump 直接写入用户选择的文件（无行数上限）
      try {
        const defaultFilename = `${database}_${new Date().toISOString().slice(0, 10)}.sql`
        await invoke<string>('export_database_sql_to_file', {
          connectionId,
          database,
          defaultFilename
        })
        showToast(t('app.databaseExported'))
      } catch (e: unknown) {
        console.error('Export SQL failed:', e)
        const errorMessage = String(e)
        if (!errorMessage.includes('用户取消')) {
          showError(t('app.exportSqlFailed', { error: errorMessage }))
        }
      }
      break
    case 'import-sql': {
      // 导入SQL文件 - 使用 Tauri 对话框
      const confirmed = await confirmDanger({
        title: t('app.importSql'),
        message: t('app.importSqlConfirm', { name: database }),
        confirmText: t('common.import'),
        requireAcknowledge: true,
      })
      if (!confirmed) break
      try {
        const filePath = await invoke<string>('pick_file_path', { format: 'sql' })
        // 选好文件后立刻弹出进度框，导入过程中的成功/失败逐条实时展示
        await startImportSql(connectionId, database, filePath)
      } catch (e: unknown) {
        const errorMessage = String(e)
        if (!errorMessage.includes('用户取消')) {
          showError(t('app.importSqlFailed', { error: errorMessage }))
        }
      }
      break
    }
  }
}

// 处理表菜单操作
async function handleTableMenu(action: string) {
  const { connectionId, database, tableName } = tableContextMenu.value
  tableContextMenu.value.show = false

  switch (action) {
    case 'view-data':
      // 切换到数据浏览视图
      currentView.value = 'data'
      selectedDatabase.value = `${connectionId}.${database}`
      // 先选中表
      selectTable(connectionId, database, tableName)
      // 再打开表
      openTable(connectionId, database, tableName)
      break
    case 'design-table':
      // 打开表格设计器
      tableDesignerData.value = { connectionId, database, tableName }
      showTableDesigner.value = true
      break
    case 'export':
      // 切换到数据浏览视图并打开表
      currentView.value = 'data'
      selectedDatabase.value = `${connectionId}.${database}`
      selectTable(connectionId, database, tableName)
      openTable(connectionId, database, tableName)
      // 调用 DataTable 的导出方法
      setTimeout(() => {
        mainContentRef.value?.dataTableRef?.showExportDialog?.()
      }, 100)
      break
    case 'import':
      // 切换到数据浏览视图并打开表
      currentView.value = 'data'
      selectedDatabase.value = `${connectionId}.${database}`
      selectTable(connectionId, database, tableName)
      openTable(connectionId, database, tableName)
      // 调用 DataTable 的导入方法
      setTimeout(() => {
        mainContentRef.value?.dataTableRef?.showImportDialog?.()
      }, 100)
      break
    case 'copy-name':
      await navigator.clipboard.writeText(tableName)
      break
    case 'refresh-tables':
      // 刷新表列表
      try {
        const result = await browserStore.loadObjectTree(connectionId, database)
        // 更新本地缓存
        if (!connectionDatabaseTables[connectionId]) {
          connectionDatabaseTables[connectionId] = {}
        }
        connectionDatabaseTables[connectionId][database] = result
        showToast(t('app.refreshSuccess'))
      } catch (e) {
        console.error('Failed to refresh tables:', e)
        showError(t('app.refreshFailed'))
      }
      break
    case 'copy-table': {
      // 复制表结构和数据
      const newTableName = tableName + '_copy'
      try {
        await browserStore.copyTable(connectionId, database, tableName, newTableName)
        // 刷新表列表并更新缓存
        const result = await browserStore.loadObjectTree(connectionId, database)
        if (!connectionDatabaseTables[connectionId]) {
          connectionDatabaseTables[connectionId] = {}
        }
        connectionDatabaseTables[connectionId][database] = result
        showToast(t('app.copyTableSuccess', { name: newTableName }))
      } catch (e: unknown) {
        showError(t('app.copyTableFailed', { error: String(e) }))
      }
      break
    }
    case 'clear-table': {
      // 清空表（DELETE - 不清除ID自增值）
      const confirmed = await confirmDanger({
        message: t('app.clearTableConfirm', { name: tableName }),
        requireAcknowledge: true,
      })
      if (!confirmed) break
      try {
        await browserStore.clearTable(connectionId, database, tableName)
        // 如果当前正在查看该表数据，刷新数据
        if (selectedTable.value === `${connectionId}.${database}.${tableName}`) {
          mainContentRef.value?.dataTableRef?.refreshData?.()
        }
        showToast(t('app.clearTableSuccess', { name: tableName }))
      } catch (e: unknown) {
        showError(t('app.clearTableFailed', { error: String(e) }))
      }
      break
    }
    case 'truncate-table': {
      // 截断表（清空表数据）
      const confirmed = await confirmDanger({
        message: t('app.truncateTableConfirm', { name: tableName }),
        requireAcknowledge: true,
      })
      if (!confirmed) break
      try {
        await browserStore.truncateTable(connectionId, database, tableName)
        // 如果当前正在查看该表数据，刷新数据
        if (selectedTable.value === `${connectionId}.${database}.${tableName}`) {
          mainContentRef.value?.dataTableRef?.refreshData?.()
        }
        showToast(t('app.truncateTableSuccess', { name: tableName }))
      } catch (e: unknown) {
        showError(t('app.truncateTableFailed', { error: String(e) }))
      }
      break
    }
    case 'delete-table': {
      // 删除表（中间面板多选时批量删除）
      const names = tableContextMenu.value.tableNames.length
        ? tableContextMenu.value.tableNames
        : [tableName]
      const confirmed = await confirmDanger({
        message:
          names.length > 1
            ? t('app.deleteTablesConfirm', { count: names.length, names: names.join(', ') })
            : t('app.deleteTableConfirm', { name: tableName }),
        requireAcknowledge: true,
      })
      if (!confirmed) break
      // 先对要删除的表逐个走脏标签关闭确认（保存/放弃/取消）；任一取消则中止整个删表，
      // 避免先 DROP 之后用户再选“保存”注定失败。
      const closed = await mainContentRef.value?.closeTableTabsByNames?.(connectionId, database, names)
      if (closed === false) break
      try {
        await browserStore.dropTables(connectionId, database, names)
        // DROP 成功后清理可能残留的 Tab（兜底，正常已在上一步关闭），避免残留失效数据
        for (const name of names) {
          mainContentRef.value?.dataTableRef?.closeTableById(`${connectionId}.${database}.${name}`)
        }
        // 如果当前正在查看其中一张表，清除选择
        if (names.some(name => selectedTable.value === `${connectionId}.${database}.${name}`)) {
          selectedTable.value = ''
        }
        // 刷新表列表并更新缓存
        const result = await browserStore.loadObjectTree(connectionId, database)
        if (!connectionDatabaseTables[connectionId]) {
          connectionDatabaseTables[connectionId] = {}
        }
        connectionDatabaseTables[connectionId][database] = result
        showToast(
          names.length > 1
            ? t('app.deleteTablesSuccess', { count: names.length })
            : t('app.deleteTableSuccess', { name: tableName })
        )
      } catch (e: unknown) {
        showError(t('app.deleteTableFailed', { error: String(e) }))
      }
      break
    }
  }
}

// 窗口大小变化时重新计算
function registerCommands() {
  registry.register({
    id: 'new-query',
    title: t('commandPalette.newQuery'),
    category: t('commandPalette.categoryTabs'),
    shortcut: 'Ctrl+N',
    available: () => !!currentConnection.value,
    action: openNewQueryTab,
  })
  registry.register({
    id: 'new-console',
    title: t('commandPalette.newConsole'),
    category: t('commandPalette.categoryTabs'),
    shortcut: 'Ctrl+Shift+T',
    available: () => !!currentConnection.value,
    action: openNewConsoleTab,
  })
  registry.register({
    id: 'close-current-tab',
    title: t('commandPalette.closeCurrentTab'),
    category: t('commandPalette.categoryTabs'),
    action: () => {
      const active = mainContentRef.value?.activeTabId
      if (active && active !== 'objects') {
        mainContentRef.value?.closeTab(active)
      }
    },
  })
  registry.register({
    id: 'refresh-object-tree',
    title: t('commandPalette.refreshObjectTree'),
    category: t('commandPalette.categoryNav'),
    // 未绑定全局快捷键（Ctrl+R 可能在 WebView 中触发重载，不抢占），不显示假提示
    available: () => !!currentConnection.value,
    action: () => {
      if (currentConnection.value) {
        void loadConnectionDatabases(currentConnection.value.id, true).then(ok => {
          if (ok) showToast(t('app.refreshSuccess'))
          else showError(t('app.refreshFailed'))
        })
      }
    },
  })
  registry.register({
    id: 'toggle-theme',
    title: themeStore.theme === 'dark' ? t('commandPalette.switchLight') : t('commandPalette.switchDark'),
    category: t('commandPalette.categoryApp'),
    shortcut: 'Ctrl+Shift+L',
    action: () => { themeStore.toggleTheme(); registry.updateCommandTitle('toggle-theme', themeStore.theme === 'dark' ? t('commandPalette.switchLight') : t('commandPalette.switchDark')) },
  })
  registry.register({
    id: 'toggle-language',
    title: t('commandPalette.switchLanguage'),
    category: t('commandPalette.categoryApp'),
    action: () => { toggleLocale(); registry.updateCommandTitle('toggle-language', t('commandPalette.switchLanguage')) },
  })
  registry.register({
    id: 'open-connection-form',
    title: t('commandPalette.openConnectionForm'),
    category: t('commandPalette.categoryApp'),
    action: openConnectionForm,
  })
}

// 已注册的表命令 id，用于清理失效项
const tableCommandIds = new Set<string>()

/**
 * 把已加载的表注册成命令面板里的「跳转到表」命令。
 *
 * 只覆盖当前已展开过的库，不做额外后端请求；表列表变化时整体对齐一次。
 */
function syncTableCommands() {
  const current = new Set<string>()
  for (const [connId, tablesByDb] of Object.entries(connectionDatabaseTables)) {
    for (const [dbName, tables] of Object.entries(tablesByDb)) {
      for (const table of tables) {
        const id = `table:${connId}.${dbName}.${table.name}`
        current.add(id)
        registry.register({
          id,
          title: table.name,
          category: `${t('commandPalette.categoryTables')} · ${dbName}`,
          action: () => openTable(connId, dbName, table.name),
        })
      }
    }
  }
  // 表被删除或连接断开后，清掉残留命令
  for (const id of tableCommandIds) {
    if (!current.has(id)) registry.unregister(id)
  }
  tableCommandIds.clear()
  for (const id of current) tableCommandIds.add(id)
}

// 语言切换后重建命令面板：registerCommands 里的 t() 是注册时快照，不重建会停留在旧语言
watch(locale, () => {
  registry.reset()
  tableCommandIds.clear()
  registerCommands()
  syncTableCommands()
})

/** 焦点的可编辑判定：`el?.closest` 在个别宿主环境（如非 Element 事件目标）不存在 */
function isEditableTarget(target: EventTarget | null): boolean {
  const el = target as HTMLElement | null
  if (!el || typeof el.closest !== 'function') return false
  return el.closest('input, textarea, select, [contenteditable="true"]') !== null
}

/** 焦点在数据表格内时，让位给 DataTable 自己的快捷键（Ctrl+N 新增行 / Ctrl+S 保存） */
function isInDataTable(target: EventTarget | null): boolean {
  const el = target as HTMLElement | null
  if (!el || typeof el.closest !== 'function') return false
  return el.closest('.data-table') !== null
}

// 新建查询/控制台需要活跃连接；无连接时（如欢迎页）明确提示而不是静默无效
function runTabCommand(id: 'new-query' | 'new-console'): boolean {
  const cmd = registry.commands.find(c => c.id === id)
  if (!cmd) return false
  if (cmd.available && !cmd.available()) {
    showInfo(t('app.connectRequired'))
    return false
  }
  registry.execute(id)
  return true
}

function onGlobalKeydown(e: KeyboardEvent) {
  const mod = e.ctrlKey || e.metaKey
  // Ctrl/Cmd+K 打开/关闭命令面板
  if (mod && (e.key === 'k' || e.key === 'K')) {
    e.preventDefault()
    if (registry.open) {
      registry.closePalette()
    } else {
      registry.openPalette()
    }
  }
  // 命令面板里展示的 Ctrl+N / Ctrl+Shift+T / Ctrl+Shift+L 在此真实绑定，
  // commandRegistry 的 shortcut 字段只登记这些已经生效的键
  if (
    mod &&
    !e.altKey &&
    !isEditableTarget(e.target) &&
    !isInDataTable(e.target) &&
    !hasOpenModal.value &&
    !registry.open
  ) {
    const key = e.key.toLowerCase()
    if (e.shiftKey) {
      if (key === 't' && runTabCommand('new-console')) {
        e.preventDefault()
        return
      }
      if (key === 'l' && registry.execute('toggle-theme')) {
        e.preventDefault()
        return
      }
    } else if (key === 'n' && runTabCommand('new-query')) {
      e.preventDefault()
      return
    }
  }
  // Esc 关闭最顶层弹窗（不抢合并态快捷键，仅在没有其它浮层接管时生效）
  if (e.key === 'Escape' && !e.defaultPrevented) {
    const closers: Array<[boolean, () => void]> = [
      [showGlobalSearch.value, () => (showGlobalSearch.value = false)],
      [showHistory.value, () => (showHistory.value = false)],
      [showTableDesigner.value, () => (showTableDesigner.value = false)],
      [showBackup.value, () => (showBackup.value = false)],
      [showMonitor.value, () => (showMonitor.value = false)],
      [showSchemaDiff.value, () => (showSchemaDiff.value = false)],
      [showAbout.value, () => (showAbout.value = false)],
      [showConnectionForm.value, () => (showConnectionForm.value = false)]
    ]
    const hit = closers.find(([open]) => open)
    if (hit) {
      hit[1]()
      e.preventDefault()
      return
    }
  }

  // 面板打开时阻止下层组件响应方向键等
  if (registry.open) {
    if (['ArrowUp', 'ArrowDown', 'Enter', 'Escape'].includes(e.key)) {
      e.stopPropagation()
    }
  }
}

// 关闭窗口/刷新前兜底：存在未保存的数据表编辑或表结构修改时提示用户确认
function handleBeforeUnload(e: BeforeUnloadEvent) {
  if (!hasUnsavedSources()) return
  e.preventDefault()
  e.returnValue = ''
}

// ===== `.sql` 文件打开：文件关联 / 单实例转发 / 拖拽 =====
interface OpenedSqlFile {
  path: string
  name: string
  content: string
}

let sqlFileUnlisten: UnlistenFn | null = null
let dragDropUnlisten: UnlistenFn | null = null

function openSqlFiles(files: OpenedSqlFile[]) {
  for (const file of files) {
    // 每个文件各开一个新查询页：不覆盖当前编辑中的内容，天然不触发未保存守卫
    mainContentRef.value?.openSqlFile(file.name, file.content)
  }
}

/** 取走后端排队的文件（启动参数与第二实例转发都入队到这里） */
async function drainPendingSqlFiles() {
  try {
    const files = await invoke<OpenedSqlFile[]>('take_pending_sql_files')
    if (files.length > 0) openSqlFiles(files)
  } catch {
    // 浏览器预览等非 Tauri 环境没有该命令，忽略
  }
}

async function setupSqlFileOpeners() {
  try {
    // 事件只作唤醒：文件可能早于前端就绪就已入队，统一从队列取，避免重复打开
    sqlFileUnlisten = await listen('open-sql-file', () => { void drainPendingSqlFiles() })
    await drainPendingSqlFiles()
  } catch {
    // 非 Tauri 环境忽略
  }

  try {
    dragDropUnlisten = await getCurrentWebview().onDragDropEvent(async (event) => {
      if (event.payload.type !== 'drop') return
      for (const path of event.payload.paths.filter(isSqlFilePath)) {
        try {
          const file = await invoke<OpenedSqlFile>('read_sql_file', { path })
          openSqlFiles([file])
        } catch (error) {
          showError(String(error))
        }
      }
    })
  } catch {
    // 非 Tauri 环境忽略
  }
}

onMounted(() => {
  // 初始化主题
  themeStore.init()

  registerCommands()
  // 表列表加载/刷新后同步「跳转到表」命令
  watch(connectionDatabaseTables, syncTableCommands, { deep: true })
  window.addEventListener('keydown', onGlobalKeydown)
  window.addEventListener('beforeunload', handleBeforeUnload)
  document.addEventListener('click', handleDocumentClick)
  // 定时拉取后端连接状态：心跳检测出的断线/重连需要主动同步到 UI
  store.startStatusPolling()
  // .sql 文件关联双击 / 第二实例转发 / 拖拽打开
  void setupSqlFileOpeners()
  // 启动静默检查更新：避开启动高峰，成功/失败/已是最新均不打扰，
  // 发现新版本时仅驱动顶部横幅（该次会话的会话内去重在 store 内处理）
  window.setTimeout(() => {
    void updaterStore.autoCheckForUpdate()
  }, UPDATE_AUTO_CHECK_DELAY_MS)
})

onUnmounted(() => {
  store.stopStatusPolling()
  importUnlisten?.()
  sqlFileUnlisten?.()
  dragDropUnlisten?.()
  document.removeEventListener('mousemove', onResize)
  document.removeEventListener('mouseup', stopResize)
  window.removeEventListener('keydown', onGlobalKeydown)
  window.removeEventListener('beforeunload', handleBeforeUnload)
  document.removeEventListener('click', handleDocumentClick)
  registry.reset()
})
</script>

<style>
* {
  box-sizing: border-box;
}

body {
  margin: 0;
  font-family: var(--font-sans);
  font-size: var(--text-base);
  color: var(--text-primary);
  background: var(--bg-primary);
}
</style>

<style scoped>
.app {
  height: 100vh;
  display: flex;
  flex-direction: column;
}

.app-body {
  flex: 1;
  display: flex;
  overflow: hidden;
}

/* 左侧边栏 (Professional Hard-edged — 硬边框划分区域) */
.sidebar-left {
  min-width: 200px;
  max-width: 400px;
  width: 240px;
  background: var(--panel);
  border-right: 1px solid var(--border-default);
  overflow: hidden;
  display: flex;
  flex-direction: column;
}

/* 右侧信息面板 (Professional Hard-edged — 硬边框划分区域) */
.sidebar-right {
  min-width: 200px;
  max-width: 800px;
  width: 280px;
  background: var(--panel);
  border-left: 1px solid var(--border-default);
  overflow: hidden;
  display: flex;
  flex-direction: column;
}

/* 拖拽分隔条 — 6px 隐形热区 + 中间 1px 可见分隔线，保证可点击 */
.resizer {
  position: relative;
  width: 6px;
  flex-shrink: 0;
  cursor: col-resize;
  user-select: none;
  -webkit-user-select: none;
}

.resizer::before {
  content: '';
  position: absolute;
  top: 0;
  bottom: 0;
  left: 50%;
  transform: translateX(-50%);
  width: 1px;
  background: var(--border-default);
  transition:
    background var(--duration-fast),
    width var(--duration-fast),
    box-shadow var(--duration-fast);
}

.resizer:hover::before,
.resizer:active::before {
  width: 2px;
  background: var(--brand-500);
  box-shadow: 0 0 3px rgba(var(--brand-500-rgb), 0.4);
}

/* 弹窗 (Professional Hard-edged — 细边框 + 极浅锐利阴影) */
.modal-overlay {
  position: fixed;
  top: 0;
  left: 0;
  right: 0;
  bottom: 0;
  background: var(--bg-overlay);
  display: flex;
  align-items: center;
  justify-content: center;
  z-index: var(--z-modal);
  padding: var(--space-4);
}

.modal-content {
  background: var(--overlay);
  border: 1px solid var(--border-default);
  border-radius: var(--radius-xl);
  box-shadow: var(--shadow-xl);
  max-width: 480px;
  width: 90%;
  max-height: 90vh;
  overflow: auto;
  animation: modal-enter var(--duration-fast) var(--ease-out);
}

@keyframes modal-enter {
  from {
    opacity: 0;
    transform: translateY(-4px);
  }
  to {
    opacity: 1;
    transform: translateY(0);
  }
}

.modal-content.modal-large {
  max-width: 1200px;
  width: 95%;
  height: 85vh;
}

/* 表格设计器：弹层本身不滚动，由内部 .designer-content 单层滚动 */
.modal-content.modal-designer {
  overflow: hidden;
}

/* 弹层打开时隐藏背景布局的滚动条，避免其在遮罩之上留下残影 */
.app.modal-open .app-body * {
  scrollbar-width: none;
}

.app.modal-open .app-body *::-webkit-scrollbar {
  display: none;
}

.modal-content.modal-connection {
  max-width: 760px;
  width: 92%;
}

/* 更新弹窗：宽于默认弹窗以容纳 release notes，内部滚动 */
.modal-content.modal-update {
  /* 与内部 .update-dialog 的设计宽度对齐，避免容器比内容宽导致右侧留白 */
  max-width: 560px;
  width: 92%;
  overflow: hidden;
}

/* 更新横幅：悬浮于头部下方右侧，不挤占布局 */
.update-banner {
  position: fixed;
  top: calc(var(--header-height) + var(--space-2));
  right: var(--space-4);
  z-index: 90;
  display: flex;
  align-items: center;
  gap: var(--space-2);
  padding: var(--space-2) var(--space-3);
  background: var(--overlay);
  border: 1px solid var(--border-default);
  border-radius: var(--radius-lg);
  box-shadow: var(--shadow-lg);
  animation: modal-enter var(--duration-fast) var(--ease-out);
}

.update-banner-text {
  font-size: var(--text-sm);
  color: var(--text-primary);
}

.update-banner-action {
  border: none;
  background: transparent;
  color: var(--brand-500);
  font-size: var(--text-sm);
  font-weight: var(--font-semibold);
  cursor: pointer;
  padding: 0 var(--space-1);
}

.update-banner-action:hover {
  text-decoration: underline;
}

.update-banner-dismiss {
  display: flex;
  align-items: center;
  justify-content: center;
  width: 22px;
  height: 22px;
  border: none;
  border-radius: var(--radius-md);
  background: transparent;
  color: var(--text-secondary);
  cursor: pointer;
}

.update-banner-dismiss:hover {
  background: var(--surface-hover);
  color: var(--text-primary);
}

.banner-slide-enter-active,
.banner-slide-leave-active {
  transition: opacity var(--duration-fast) var(--ease-out),
    transform var(--duration-fast) var(--ease-out);
}

.banner-slide-enter-from,
.banner-slide-leave-to {
  opacity: 0;
  transform: translateY(-6px);
}

/* 备份还原：内容较少，使用紧凑宽度，并保证下拉列表有足够展开空间 */
.modal-content.modal-backup {
  max-width: 560px;
  width: 92%;
  min-height: 480px;
}

/* 导入进度：需要容纳逐条执行流水 */
.modal-content.modal-import {
  max-width: 680px;
  width: 92%;
}

.modal-content.modal-about {
  max-width: 520px;
  width: 92%;
}

/* 右键菜单样式已移入 components/ui/ContextMenu.vue */

/* Mobile styles */
@media (max-width: 767px) {

  /* Sidebar as drawer */
  .sidebar-left {
    position: fixed;
    left: 0;
    top: var(--header-height);
    bottom: 0;
    width: 280px !important;
    min-width: 280px !important;
    z-index: var(--z-modal);
    transform: translateX(-100%);
    transition: transform var(--duration-normal);
  }

  .app-body.sidebar-open .sidebar-left {
    transform: translateX(0);
  }

  /* Add backdrop */
  .app-body.sidebar-open::before {
    content: '';
    position: fixed;
    inset: var(--header-height) 0 0 0;
    background: var(--bg-overlay);
    z-index: var(--z-modal-backdrop);
  }
}

/* Tablet styles */
@media (max-width: 1023px) {

  /* Info panel as drawer (Professional Hard-edged — 用硬边框替代大阴影) */
  .sidebar-right {
    position: fixed;
    right: 0;
    top: var(--header-height);
    bottom: 0;
    width: 320px !important;
    min-width: 320px !important;
    z-index: var(--z-modal);
    transform: translateX(100%);
    transition: transform var(--duration-fast);
    border-left: 1px solid var(--border-default);
  }

  .app-body.panel-open .sidebar-right {
    transform: translateX(0);
    box-shadow: none;
  }

  /* Add backdrop for panel */
  .app-body.panel-open::after {
    content: '';
    position: fixed;
    inset: var(--header-height) 0 0 0;
    background: var(--bg-overlay);
    z-index: var(--z-modal-backdrop);
  }
}

/* Touch device optimizations */

/* High DPI screens — resizer 基础已是 1px，无需额外缩小 */
</style>
