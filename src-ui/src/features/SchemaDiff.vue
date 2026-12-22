<template>
  <div class="schema-diff">
    <!-- 头部 -->
    <div class="diff-header">
      <div class="header-title">
        <GitCompare :size="18" class="title-icon" />
        <h2>{{ t('schemaDiff.title') }}</h2>
        <span class="header-hint">{{ t('schemaDiff.hint') }}</span>
      </div>
      <button class="icon-btn" :title="t('common.close')" @click="emit('close')" :aria-label="t('common.close')">
        <X :size="18" />
      </button>
    </div>

    <!-- 选择区 -->
    <div class="compare-bar">
      <div class="endpoint">
        <div class="endpoint-label">
          <span class="dot dot-source"></span>{{ t('schemaDiff.sourceLabel') }}
        </div>
        <div class="endpoint-fields">
          <Select
            v-model="sourceConnectionId"
            :options="connectionOptions"
            :placeholder="t('schemaDiff.selectConnection')"
          />
          <Select
            v-model="sourceDatabase"
            :options="sourceScopes"
            :disabled="!sourceConnectionId || dbLoading.source"
            :placeholder="dbLoading.source ? t('common.loading') : t('schemaDiff.selectDatabase')"
            searchable
          />
        </div>
      </div>

      <button class="swap-btn" :title="t('schemaDiff.swap')" @click="swapEndpoints" :aria-label="t('schemaDiff.swap')">
        <ArrowLeftRight :size="18" />
      </button>

      <div class="endpoint">
        <div class="endpoint-label">
          <span class="dot dot-target"></span>{{ t('schemaDiff.targetLabel') }}
        </div>
        <div class="endpoint-fields">
          <Select
            v-model="targetConnectionId"
            :options="connectionOptions"
            :placeholder="t('schemaDiff.selectConnection')"
          />
          <Select
            v-model="targetDatabase"
            :options="targetScopes"
            :disabled="!targetConnectionId || dbLoading.target"
            :placeholder="dbLoading.target ? t('common.loading') : t('schemaDiff.selectDatabase')"
            searchable
          />
        </div>
      </div>

      <Button
        :variant="mode === 'data' ? 'secondary' : 'primary'"
        :class="{ 'refresh-btn': mode === 'data' }"
        :icon="mode === 'data' ? RefreshCw : Play"
        :loading="comparing"
        :disabled="!canCompare"
        @click="runCompare()"
      >
        {{ mode === 'data' ? t('schemaDiff.refreshTables') : t('schemaDiff.compare') }}
      </Button>
    </div>

    <!-- 模式切换：结构 | 数据 -->
    <div class="mode-bar">
      <div class="mode-tabs">
        <button
          class="mode-tab"
          :class="{ active: mode === 'structure' }"
          @click="setMode('structure')"
        >
          <GitCompare :size="14" /> {{ t('schemaDiff.modeStructure') }}
        </button>
        <button
          class="mode-tab"
          :class="{ active: mode === 'data' }"
          @click="setMode('data')"
        >
          <Database :size="14" /> {{ t('schemaDiff.modeData') }}
        </button>
      </div>
      <label v-if="mode === 'data'" class="delete-toggle" :title="t('schemaDiff.deleteWarning')">
        <input v-model="includeDeletes" type="checkbox" />
        <span>{{ t('schemaDiff.includeDeletes') }}</span>
      </label>
    </div>

    <div v-if="usesScopes" class="scope-hint">
      <AlertCircle :size="14" />
      <span>{{ t('schemaDiff.pgScopeHint') }}</span>
    </div>

    <div v-if="crossDatabaseApplyBlocked" class="scope-warning">
      <AlertCircle :size="14" />
      <span>{{ t('schemaDiff.crossDatabaseApplyUnsupported') }}</span>
    </div>

    <div v-if="errorMessage" class="diff-error">
      <AlertCircle :size="16" />
      <span>{{ errorMessage }}</span>
    </div>

    <div v-if="successMessage" class="diff-success">
      <CheckCircle2 :size="16" />
      <span>{{ successMessage }}</span>
    </div>

    <!-- 空状态 -->
    <div v-if="!hasResult && !tableSelectorVisible" class="diff-empty">
      <GitCompare :size="40" class="empty-icon" />
      <p>{{ t('schemaDiff.emptyTitle') }}</p>
      <span>{{ t('schemaDiff.emptyHint') }}</span>
    </div>

    <!-- 数据模式：先选择要对比的表 -->
    <div v-else-if="tableSelectorVisible" class="table-selector">
      <div class="selector-header">
        <div class="selector-title">
          <h3>{{ t('schemaDiff.dataSelectTables') }}</h3>
          <span class="selector-hint">{{ t('schemaDiff.dataSelectHint', { count: selectableCommonTables.length }) }}</span>
        </div>
        <div class="selector-tools">
          <input
            v-model="tableSearch"
            class="selector-search"
            :placeholder="t('schemaDiff.dataSearchTable')"
          />
          <Button size="xs" variant="text" @click="selectAllCommonTables(true)">{{ t('schemaDiff.selectAll') }}</Button>
          <Button size="xs" variant="text" @click="selectAllCommonTables(false)">{{ t('schemaDiff.selectNone') }}</Button>
        </div>
      </div>
      <div ref="selectorListRef" class="selector-list" @keydown="handleSelectorListKeydown">
        <label
          v-for="table in filteredCommonTables"
          :key="table.name"
          class="selector-item"
          :class="{ disabled: table.skipped }"
        >
          <input
            type="checkbox"
            :checked="selectedTables.has(table.name)"
            :disabled="table.skipped"
            @change="toggleTableSelection(table.name, ($event.target as HTMLInputElement).checked)"
          />
          <span class="selector-name" :title="table.name">{{ table.name }}</span>
          <span class="selector-rows">~{{ table.source_rows ?? '?' }} / ~{{ table.target_rows ?? '?' }}</span>
          <span v-if="table.skipped" class="badge changed">{{ t('schemaDiff.skipped') }}</span>
          <span v-else-if="!table.keyed" class="badge changed" :title="t('schemaDiff.noKeyedHint')">{{ t('schemaDiff.appendOnly') }}</span>
        </label>
        <div v-if="filteredCommonTables.length === 0" class="list-empty">{{ t('schemaDiff.dataNoCommonTables') }}</div>
      </div>
      <div class="selector-footer">
        <span>{{ t('schemaDiff.selectedCount', { count: selectedTables.size }) }}</span>
        <Button
          variant="primary"
          :loading="comparing"
          :disabled="selectedTables.size === 0"
          @click="executeDataCompare"
        >
          <Play :size="14" /> {{ t('schemaDiff.executeDataCompare') }}
        </Button>
      </div>
    </div>

    <template v-if="mode === 'structure' && diff">
      <!-- 概览 -->
      <div class="summary-bar">
        <div class="summary-group">
          <span class="summary-label">{{ t('schemaDiff.summaryTables') }}</span>
          <span class="summary-chip added">{{ t('schemaDiff.addedCount', { count: diff.summary.added_tables }) }}</span>
          <span class="summary-chip changed">{{ t('schemaDiff.changedCount', { count: diff.summary.changed_tables }) }}</span>
          <span class="summary-chip removed">{{ t('schemaDiff.removedCount', { count: diff.summary.removed_tables }) }}</span>
        </div>
        <div class="summary-group">
          <span class="summary-label">{{ t('schemaDiff.summaryColumns') }}</span>
          <span class="summary-chip added">{{ diff.summary.added_columns }}</span>
          <span class="summary-chip changed">{{ diff.summary.changed_columns }}</span>
          <span class="summary-chip removed">{{ diff.summary.removed_columns }}</span>
        </div>
        <div class="summary-group">
          <span class="summary-label">{{ t('schemaDiff.summaryIndexes') }}</span>
          <span class="summary-chip added">{{ diff.summary.added_indexes }}</span>
          <span class="summary-chip changed">{{ diff.summary.changed_indexes }}</span>
          <span class="summary-chip removed">{{ diff.summary.removed_indexes }}</span>
        </div>
        <Button
          size="sm"
          :icon="Copy"
          :disabled="diff.statements.length === 0"
          @click="copyStatements(diff.statements, 'all')"
        >
          {{ copiedKey === 'all' ? t('common.copied') : t('schemaDiff.copyAll') }}
        </Button>
      </div>

      <div v-if="diff.tables.length === 0" class="diff-empty compact">
        <CheckCircle2 :size="32" class="empty-icon success" />
        <p>{{ t('schemaDiff.noDiff') }}</p>
      </div>

      <div v-else class="diff-main">
        <!-- 左侧：表列表 -->
        <div class="table-list">
          <div class="filter-tabs">
            <button
              v-for="tab in filterTabs"
              :key="tab.key"
              class="filter-tab"
              :class="{ active: filter === tab.key }"
              @click="filter = tab.key"
            >
              {{ tab.label }} {{ tab.count }}
            </button>
          </div>
          <div ref="structureListRef" class="table-items" @keydown="handleStructureListKeydown">
            <div
              v-for="table in filteredTables"
              :key="table.name"
              class="table-item"
              tabindex="0"
              :data-table-name="table.name"
              :class="[table.change, { active: activeTable?.name === table.name }]"
              @click="selectedTableName = table.name"
            >
              <span class="table-name" :title="table.name">{{ table.name }}</span>
              <span class="badge" :class="table.change">{{ changeLabel(table.change) }}</span>
            </div>
            <div v-if="filteredTables.length === 0" class="list-empty">{{ t('schemaDiff.noMatchingTables') }}</div>
          </div>
        </div>

        <!-- 右侧：明细 -->
        <div v-if="activeTable" class="detail-pane">
          <div class="detail-header">
            <h3>{{ activeTable.name }}</h3>
            <span class="badge" :class="activeTable.change">{{ changeLabel(activeTable.change) }}</span>
            <div class="detail-actions">
              <Button
                size="xs"
                variant="danger"
                :icon="Zap"
                :loading="applying"
                :disabled="activeTable.statements.length === 0 || applying || !canApply"
                :title="!canApply ? t('schemaDiff.crossDatabaseApplyUnsupported') : ''"
                @click="applyTableDiff"
              >
                {{ applying ? t('schemaDiff.applying') : t('schemaDiff.apply') }}
              </Button>
              <Button
                size="xs"
                variant="text"
                :icon="Copy"
                @click="copyStatements(activeTable.statements, activeTable.name)"
              >
                {{ copiedKey === activeTable.name ? t('common.copied') : t('schemaDiff.copyTable') }}
              </Button>
            </div>
          </div>

          <div class="detail-body">
            <!-- 只读风险提示：不改写数据，仅提醒先清理目标库存量数据 -->
            <div v-if="hasDataConversionRisk" class="data-risk-banner">
              <AlertTriangle :size="14" />
              <span>{{ t('schemaDiff.dataRiskBanner') }}</span>
            </div>
            <section v-if="activeTable.columns.length > 0" class="diff-section">
              <h4>{{ t('schemaDiff.columnsDiff', { count: activeTable.columns.length }) }}</h4>
              <div
                v-for="column in activeTable.columns"
                :key="column.name"
                class="diff-row"
              >
                <span class="row-name">{{ column.name }}</span>
                <span class="badge small" :class="column.change">{{ changeLabel(column.change) }}</span>
                <span class="row-detail">{{ columnDetail(column) }}</span>
                <span
                  v-if="column.data_conversion_risk"
                  class="risk-badge"
                  :title="t('schemaDiff.dataRiskBanner')"
                >{{ t('schemaDiff.dataRiskColumn') }}</span>
              </div>
            </section>

            <section v-if="activeTable.indexes.length > 0" class="diff-section">
              <h4>{{ t('schemaDiff.indexesDiff', { count: activeTable.indexes.length }) }}</h4>
              <div
                v-for="index in activeTable.indexes"
                :key="index.name"
                class="diff-row"
              >
                <span class="row-name">{{ index.name }}</span>
                <span class="badge small" :class="index.change">{{ changeLabel(index.change) }}</span>
                <span class="row-detail">{{ indexDetail(index) }}</span>
              </div>
            </section>

            <section class="diff-section">
              <h4>{{ t('schemaDiff.statements') }}</h4>
              <pre class="statement-block" v-html="highlightStatements(activeTable.statements) || t('schemaDiff.noStatements')"></pre>
            </section>
          </div>
        </div>
      </div>
    </template>

    <template v-else-if="mode === 'data' && dataDiff">
      <!-- 数据差异概览 -->
      <div class="summary-bar">
        <div class="summary-group">
          <span class="summary-label">{{ t('schemaDiff.dataSummaryTables') }}</span>
          <span class="summary-chip changed">{{ dataDiff.summary.compared_tables }}</span>
          <span class="summary-chip added">{{ t('schemaDiff.dataIdentical', { count: dataDiff.summary.identical_tables }) }}</span>
        </div>
        <div class="summary-group">
          <span class="summary-label">{{ t('schemaDiff.insertRows') }}</span>
          <span class="summary-chip added">{{ dataDiff.summary.inserted_rows }}</span>
        </div>
        <div class="summary-group">
          <span class="summary-label">{{ t('schemaDiff.updateRows') }}</span>
          <span class="summary-chip changed">{{ dataDiff.summary.updated_rows }}</span>
        </div>
        <div class="summary-group">
          <span class="summary-label">{{ t('schemaDiff.deleteRows') }}</span>
          <span class="summary-chip removed">{{ dataDiff.summary.deleted_rows }}</span>
        </div>
        <Button
          size="sm"
          :icon="Copy"
          :disabled="dataStatements.length === 0"
          @click="copyStatements(dataStatements, 'data-all')"
        >
          {{ copiedKey === 'data-all' ? t('common.copied') : t('schemaDiff.copyAll') }}
        </Button>
        <Button
          size="sm"
          variant="danger"
          :icon="Zap"
          :loading="applyingData"
          :disabled="dataGroups.length === 0 || applyingData || !canApply"
          :title="!canApply ? t('schemaDiff.crossDatabaseApplyUnsupported') : ''"
          @click="applyDataGroups(dataGroups)"
        >
          {{ t('schemaDiff.applyAllData') }}
        </Button>
      </div>

      <div v-if="dataDiff.tables.length === 0" class="diff-empty compact">
        <CheckCircle2 :size="32" class="empty-icon success" />
        <p>{{ t('schemaDiff.dataNoDiff') }}</p>
      </div>

      <div v-else class="diff-main">
        <!-- 左侧：表列表 -->
        <div class="table-list">
          <div class="filter-tabs">
            <button
              v-for="tab in dataFilterTabs"
              :key="tab.key"
              class="filter-tab"
              :class="{ active: dataFilter === tab.key }"
              @click="dataFilter = tab.key"
            >
              {{ tab.label }} {{ tab.count }}
            </button>
          </div>
          <div ref="dataListRef" class="table-items" @keydown="handleDataListKeydown">
            <div
              v-for="table in filteredDataTables"
              :key="table.name"
              class="table-item"
              tabindex="0"
              :data-table-name="table.name"
              :class="{ active: activeDataTable?.name === table.name }"
              @click="selectedDataTableName = table.name"
            >
              <span class="table-name" :title="table.name">{{ table.name }}</span>
              <span v-if="table.skipped_reason" class="badge changed">{{ t('schemaDiff.skipped') }}</span>
              <span v-else class="row-counts">
                <span v-if="table.inserted_rows > 0" class="count added">+{{ table.inserted_rows }}</span>
                <span v-if="table.updated_rows > 0" class="count changed">~{{ table.updated_rows }}</span>
                <span v-if="table.deleted_rows > 0" class="count removed">-{{ table.deleted_rows }}</span>
              </span>
            </div>
            <div v-if="filteredDataTables.length === 0" class="list-empty">{{ t('schemaDiff.noMatchingTables') }}</div>
          </div>
        </div>

        <!-- 右侧：明细 -->
        <div v-if="activeDataTable" class="detail-pane">
          <div class="detail-header">
            <h3>{{ activeDataTable.name }}</h3>
            <div class="detail-actions">
              <Button
                size="xs"
                variant="danger"
                :icon="Zap"
                :loading="applyingData"
                :disabled="dataTableStatements(activeDataTable).length === 0 || applyingData || !canApply"
                :title="!canApply ? t('schemaDiff.crossDatabaseApplyUnsupported') : ''"
                @click="applyDataGroups([{ table: activeDataTable.name, statements: dataTableStatements(activeDataTable) }])"
              >
                {{ applyingData ? t('schemaDiff.applying') : t('schemaDiff.apply') }}
              </Button>
              <Button
                size="xs"
                variant="text"
                :icon="Copy"
                @click="copyStatements(dataTableStatements(activeDataTable), activeDataTable.name)"
              >
                {{ copiedKey === activeDataTable.name ? t('common.copied') : t('schemaDiff.copyTable') }}
              </Button>
            </div>
          </div>

          <div class="detail-body">
            <div v-if="activeDataTable.skipped_reason" class="scope-warning">
              <AlertTriangle :size="14" />
              <span>{{ t('schemaDiff.dataSkippedReason', { reason: activeDataTable.skipped_reason }) }}</span>
            </div>
            <div v-else-if="!activeDataTable.keyed" class="scope-hint">
              <AlertCircle :size="14" />
              <span>{{ t('schemaDiff.noKeyedHint') }}</span>
            </div>

            <section v-if="activeDataTable.insert_statements.length > 0" class="diff-section">
              <h4>{{ t('schemaDiff.insertPreview', { count: activeDataTable.inserted_rows }) }}</h4>
              <pre class="statement-block" v-html="highlightStatements(previewStatements(activeDataTable.insert_statements))"></pre>
            </section>

            <section v-if="activeDataTable.update_statements.length > 0" class="diff-section">
              <h4>{{ t('schemaDiff.updatePreview', { count: activeDataTable.updated_rows }) }}</h4>
              <pre class="statement-block" v-html="highlightStatements(previewStatements(activeDataTable.update_statements))"></pre>
            </section>

            <section v-if="activeDataTable.delete_statements.length > 0" class="diff-section">
              <h4>{{ t('schemaDiff.deletePreview', { count: activeDataTable.deleted_rows }) }}</h4>
              <div class="data-risk-banner">
                <AlertTriangle :size="14" />
                <span>{{ t('schemaDiff.deleteWarning') }}</span>
              </div>
              <pre class="statement-block" v-html="highlightStatements(previewStatements(activeDataTable.delete_statements))"></pre>
            </section>
          </div>
        </div>
      </div>
    </template>

    <!-- 底部 -->
    <div class="diff-footer">
      <span v-if="resultTargetDatabase" class="footer-hint">
        {{ t('schemaDiff.footerBefore') }} <code>{{ resultTargetDatabase }}</code> {{ t('schemaDiff.footerAfter') }}
      </span>
      <span v-else class="footer-hint"></span>
      <Button variant="ghost" @click="emit('close')">{{ t('common.close') }}</Button>
    </div>
  </div>
</template>

<script setup lang="ts">
import { computed, onUnmounted, reactive, ref, watch } from 'vue'
import {
  AlertCircle,
  AlertTriangle,
  ArrowLeftRight,
  CheckCircle2,
  Copy,
  Database,
  GitCompare,
  Play,
  RefreshCw,
  X,
  Zap
} from 'lucide-vue-next'
import Select from '@/components/ui/Select.vue'
import Button from '@/components/ui/Button.vue'
import { invoke } from '@tauri-apps/api/core'
import {
  useDataBrowserStore,
  type CommonTableInfo,
  type DataApplyGroup,
  type DataDiff,
  type DataTableDiff,
  type DiffChange,
  type SchemaColumnDiff,
  type SchemaDiff,
  type SchemaIndexDiff
} from '@/stores/dataBrowser'
import type { ConnectionStatus } from '@/stores/connection'
import { t } from '@/i18n'
import { confirmDanger } from '@/composables/useConfirm'
import { useToast } from '@/composables/useToast'
import { capabilitiesOf } from '@/utils/driver'
import { formatSql } from '@/utils/sql'
import { useListKeyboardNav } from '@/composables/useListKeyboardNav'

const props = withDefaults(defineProps<{
  connections: ConnectionStatus[]
  initialConnectionId?: string
  initialDatabase?: string
}>(), {
  initialConnectionId: '',
  initialDatabase: ''
})

const emit = defineEmits<{
  close: []
}>()

const dataBrowser = useDataBrowserStore()
const { success: showSuccess } = useToast()

const SYSTEM_DATABASES = ['information_schema', 'mysql', 'performance_schema', 'sys']

type ScopeKind = 'database' | 'schema'

interface CompareEndpointSnapshot {
  sourceConnectionId: string
  sourceDatabase: string
  targetConnectionId: string
  targetDatabase: string
  sourceUsesScopes: boolean
  targetUsesScopes: boolean
  sourceScopeKind: ScopeKind
  targetScopeKind: ScopeKind
  targetConnectionDatabase: string
}

const ENDPOINT_CHANGED_MESSAGE = '源端点或目标端点已变化，请重新比较后再应用。'

const sourceConnectionId = ref(props.initialConnectionId || props.connections[0]?.id || '')
const targetConnectionId = ref(props.initialConnectionId || props.connections[0]?.id || '')
const sourceDatabase = ref(props.initialDatabase)
const targetDatabase = ref('')

const dbCache = reactive<Record<string, string[]>>({})
/** PG 下当前连接库内的 schema 列表（用于把两端都当作「作用域」选择） */
const schemaCache = reactive<Record<string, string[]>>({})
const dbLoading = reactive({ source: false, target: false })

const comparing = ref(false)
const applying = ref(false)
const errorMessage = ref('')
const successMessage = ref('')
const diff = ref<SchemaDiff | null>(null)
const comparedEndpoint = ref<CompareEndpointSnapshot | null>(null)
const filter = ref<DiffChange | 'all'>('all')
const selectedTableName = ref('')
const copiedKey = ref('')
const structureListRef = ref<HTMLElement | null>(null)
const dataListRef = ref<HTMLElement | null>(null)
const selectorListRef = ref<HTMLElement | null>(null)

/** 对比模式：structure=表结构，data=表数据 */
type CompareMode = 'structure' | 'data'
const mode = ref<CompareMode>('structure')
const includeDeletes = ref(false)
const dataDiff = ref<DataDiff | null>(null)
type DataFilter = 'all' | 'insert' | 'update' | 'delete' | 'skipped'
const dataFilter = ref<DataFilter>('all')
const selectedDataTableName = ref('')
const applyingData = ref(false)

/** 数据对比先选表：共有表清单与勾选状态 */
const commonTables = ref<CommonTableInfo[] | null>(null)
const selectedTables = ref<Set<string>>(new Set())
const tableSearch = ref('')

let compareSequence = 0
let copiedTimer: ReturnType<typeof setTimeout> | undefined

onUnmounted(() => {
  if (copiedTimer) clearTimeout(copiedTimer)
})

const connectionOptions = computed(() =>
  props.connections.map((connection) => ({
    label: `${connection.name} (${connection.host}:${connection.port})`,
    value: connection.id
  }))
)


function connectionOf(connectionId: string): ConnectionStatus | undefined {
  return props.connections.find(connection => connection.id === connectionId)
}

function isSchemaScope(connectionId: string): boolean {
  return capabilitiesOf(connectionOf(connectionId)?.driver).tableQualification === 'schema'
}

/** 作用域选项：PG 把「数据库」与「当前库内的 schema」都作为可选作用域（标签区分） */
function scopeOptionsFor(connectionId: string): { value: string; label: string }[] {
  const databases = dbCache[connectionId] ?? []
  if (!isSchemaScope(connectionId)) {
    return databases.map(name => ({ value: name, label: name }))
  }
  const currentDatabase = connectionOf(connectionId)?.database ?? ''
  const databaseOption = (name: string) => ({
    value: name,
    label: t('schemaDiff.databaseScope', { name }),
  })
  const current = databases.filter(name => name === currentDatabase).map(databaseOption)
  const others = databases.filter(name => name !== currentDatabase).map(databaseOption)
  const schemas = (schemaCache[connectionId] ?? []).map(name => ({
    value: name,
    label: t('schemaDiff.schemaScope', { name }),
  }))
  // 当前连接库排最前，其次当前库内 schema，最后其它数据库
  return [...current, ...schemas, ...others]
}

const sourceScopes = computed(() => scopeOptionsFor(sourceConnectionId.value))
const targetScopes = computed(() => scopeOptionsFor(targetConnectionId.value))
const sourceUsesScopes = computed(() => isSchemaScope(sourceConnectionId.value))
const targetUsesScopes = computed(() => isSchemaScope(targetConnectionId.value))
const usesScopes = computed(() => sourceUsesScopes.value || targetUsesScopes.value)

/** 作用域类型：PG 下若所选名称是当前连接库内的 schema 则为 schema，否则按整库处理 */
function scopeKindOf(connectionId: string, scope: string): ScopeKind {
  if (!isSchemaScope(connectionId)) return 'database'
  return (schemaCache[connectionId] ?? []).includes(scope) ? 'schema' : 'database'
}

const sourceScopeKind = computed(() => scopeKindOf(sourceConnectionId.value, sourceDatabase.value))
const targetScopeKind = computed(() => scopeKindOf(targetConnectionId.value, targetDatabase.value))

/** 跨库 apply 暂不支持：后端只会把 DDL 落到连接配置库 */
const targetConnectionDatabase = computed(
  () => connectionOf(targetConnectionId.value)?.database ?? ''
)
const crossDatabaseApplyBlocked = computed(
  () =>
    targetUsesScopes.value &&
    targetScopeKind.value === 'database' &&
    Boolean(targetDatabase.value) &&
    targetDatabase.value !== targetConnectionDatabase.value
)

const canCompare = computed(() =>
  Boolean(sourceConnectionId.value && sourceDatabase.value &&
    targetConnectionId.value && targetDatabase.value) && !comparing.value
)

/** 目标作用域跨库时禁止 apply（后端只把 DDL 落到连接配置库） */
const canApply = computed(() => !crossDatabaseApplyBlocked.value)

function captureCompareEndpoint(): CompareEndpointSnapshot {
  return {
    sourceConnectionId: sourceConnectionId.value,
    sourceDatabase: sourceDatabase.value,
    targetConnectionId: targetConnectionId.value,
    targetDatabase: targetDatabase.value,
    sourceUsesScopes: sourceUsesScopes.value,
    targetUsesScopes: targetUsesScopes.value,
    sourceScopeKind: sourceScopeKind.value,
    targetScopeKind: targetScopeKind.value,
    targetConnectionDatabase: targetConnectionDatabase.value
  }
}

function isSameCompareEndpoint(
  left: CompareEndpointSnapshot,
  right: CompareEndpointSnapshot
): boolean {
  return left.sourceConnectionId === right.sourceConnectionId &&
    left.sourceDatabase === right.sourceDatabase &&
    left.targetConnectionId === right.targetConnectionId &&
    left.targetDatabase === right.targetDatabase &&
    left.sourceUsesScopes === right.sourceUsesScopes &&
    left.targetUsesScopes === right.targetUsesScopes &&
    left.sourceScopeKind === right.sourceScopeKind &&
    left.targetScopeKind === right.targetScopeKind &&
    left.targetConnectionDatabase === right.targetConnectionDatabase
}

/** 端点变化后，旧请求和旧差异都不得再参与展示或应用 */
function invalidateComparison() {
  compareSequence += 1
  comparing.value = false
  diff.value = null
  dataDiff.value = null
  commonTables.value = null
  selectedTables.value = new Set()
  tableSearch.value = ''
  comparedEndpoint.value = null
  selectedTableName.value = ''
  selectedDataTableName.value = ''
  filter.value = 'all'
  dataFilter.value = 'all'
}

function setMode(next: CompareMode) {
  if (mode.value === next) return
  invalidateComparison()
  mode.value = next
}

function rejectStaleApply() {
  invalidateComparison()
  errorMessage.value = ENDPOINT_CHANGED_MESSAGE
}

const filterTabs = computed(() => {
  if (!diff.value) return []
  return [
    { key: 'all' as const, label: t('common.all'), count: diff.value.tables.length },
    { key: 'added' as const, label: t('schemaDiff.added'), count: diff.value.summary.added_tables },
    { key: 'changed' as const, label: t('schemaDiff.changed'), count: diff.value.summary.changed_tables },
    { key: 'removed' as const, label: t('schemaDiff.removed'), count: diff.value.summary.removed_tables }
  ]
})

const filteredTables = computed(() => {
  if (!diff.value) return []
  if (filter.value === 'all') return diff.value.tables
  return diff.value.tables.filter((table) => table.change === filter.value)
})

const activeTable = computed(() => {
  const tables = filteredTables.value
  return tables.find((table) => table.name === selectedTableName.value) ?? tables[0] ?? null
})

// 当前表是否存在字符列改数值列的数据兼容风险（只读检测，用于展示提示）
const hasDataConversionRisk = computed(() =>
  activeTable.value?.columns.some((column) => column.data_conversion_risk) ?? false
)

function changeLabel(change: DiffChange): string {
  if (change === 'added') return t('schemaDiff.added')
  if (change === 'removed') return t('schemaDiff.removed')
  return t('schemaDiff.changed')
}

function columnDetail(column: SchemaColumnDiff): string {
  if (column.details.length > 0) return column.details.join('；')
  return column.source ?? column.target ?? ''
}

function indexDetail(index: SchemaIndexDiff): string {
  return index.source ?? index.target ?? ''
}

function preferredDatabase(databases: string[], current: string): string {
  if (current && databases.includes(current)) return current
  return databases.find((name) => !SYSTEM_DATABASES.includes(name)) ?? databases[0] ?? ''
}

async function loadDatabases(connectionId: string): Promise<string[]> {
  if (!connectionId) return []
  const cached = dbCache[connectionId]
  if (cached) return cached
  try {
    const databases = await dataBrowser.listDatabases(connectionId)
    dbCache[connectionId] = databases
    return databases
  } catch (err) {
    errorMessage.value = t('schemaDiff.loadDatabasesFailed', { message: String(err) })
    return []
  }
}

/** PG 下加载当前连接库内的 schema 列表，用于作用域选择 */
async function loadScopes(connectionId: string): Promise<string[]> {
  if (!connectionId || !isSchemaScope(connectionId)) return []
  const currentDatabase = connectionOf(connectionId)?.database
  if (!currentDatabase) return []
  try {
    const objects = await invoke<{ name: string; object_type: string; schema?: string }[]>(
      'get_object_tree',
      { connectionId, database: currentDatabase }
    )
    const schemas = Array.from(
      new Set(objects.map(object => object.schema).filter((schema): schema is string => Boolean(schema)))
    ).sort()
    schemaCache[connectionId] = schemas
    return schemas
  } catch (err) {
    schemaCache[connectionId] = []
    errorMessage.value = t('schemaDiff.loadScopesFailed', { message: String(err) })
    return []
  }
}

async function syncDatabases(
  connectionId: string,
  database: { value: string },
  setLoading: (loading: boolean) => void
) {
  if (!connectionId) {
    database.value = ''
    return
  }
  setLoading(true)
  try {
    await loadDatabases(connectionId)
    await loadScopes(connectionId)
    // PG 的作用域既包含整库也包含 schema，统一按 value 列表做默认选择
    const scopes = scopeOptionsFor(connectionId).map(option => option.value)
    if (scopes.length > 0) {
      const next = preferredDatabase(scopes, database.value)
      if (next !== database.value) {
        database.value = next
      }
    }
  } finally {
    setLoading(false)
  }
}

watch(sourceConnectionId, (id) => {
  invalidateComparison()
  void syncDatabases(id, sourceDatabase, (value) => {
    dbLoading.source = value
  })
}, { immediate: true })

watch(targetConnectionId, (id) => {
  invalidateComparison()
  void syncDatabases(id, targetDatabase, (value) => {
    dbLoading.target = value
  })
}, { immediate: true })

watch([sourceDatabase, targetDatabase], () => {
  invalidateComparison()
})

// 勾选「生成 DELETE」后按已选表重新对比，让后端按新口径生成语句
watch(includeDeletes, () => {
  if (mode.value === 'data' && dataDiff.value) {
    void executeDataCompare()
  }
})

// 数据模式：两端选择齐备后自动加载共有表选择面板，无需再点「开始对比」
watch([mode, sourceConnectionId, targetConnectionId, sourceDatabase, targetDatabase], () => {
  if (mode.value === 'data') {
    if (sourceConnectionId.value && sourceDatabase.value &&
        targetConnectionId.value && targetDatabase.value) {
      void prepareDataCompare()
    } else {
      commonTables.value = null
      selectedTables.value = new Set()
    }
  }
})

watch([sourceUsesScopes, targetUsesScopes, sourceScopeKind, targetScopeKind, targetConnectionDatabase], () => {
  if (comparing.value || comparedEndpoint.value) {
    invalidateComparison()
  }
})

function swapEndpoints() {
  invalidateComparison()
  const connection = sourceConnectionId.value
  const database = sourceDatabase.value
  sourceConnectionId.value = targetConnectionId.value
  targetConnectionId.value = connection
  sourceDatabase.value = targetDatabase.value
  targetDatabase.value = database
}

async function runCompare(endpoint?: CompareEndpointSnapshot) {
  const snapshot = endpoint ?? captureCompareEndpoint()
  if (!snapshot.sourceConnectionId || !snapshot.sourceDatabase ||
      !snapshot.targetConnectionId || !snapshot.targetDatabase) return
  if (snapshot.sourceConnectionId === snapshot.targetConnectionId &&
      snapshot.sourceDatabase === snapshot.targetDatabase) {
    errorMessage.value = t('schemaDiff.sameDatabase')
    return
  }
  // 数据模式：「开始对比」按钮只负责刷新共有表清单（正常由端点变化自动触发）
  if (mode.value === 'data') {
    await prepareDataCompare(snapshot)
    return
  }
  // PG 两侧作用域类型必须一致：整库 vs schema 无法对比（后端也会校验，这里提前给出可读提示）
  if ((snapshot.sourceUsesScopes || snapshot.targetUsesScopes) &&
      snapshot.sourceScopeKind !== snapshot.targetScopeKind) {
    errorMessage.value = t('schemaDiff.scopeMismatch')
    return
  }

  const requestSequence = ++compareSequence
  comparing.value = true
  errorMessage.value = ''
  try {
    const result = await dataBrowser.compareSchemas(
      snapshot.sourceConnectionId,
      snapshot.sourceDatabase,
      snapshot.targetConnectionId,
      snapshot.targetDatabase
    )
    if (requestSequence !== compareSequence ||
        !isSameCompareEndpoint(snapshot, captureCompareEndpoint())) return
    diff.value = result
    comparedEndpoint.value = snapshot
    filter.value = 'all'
    selectedTableName.value = result.tables[0]?.name ?? ''
  } catch (err) {
    if (requestSequence !== compareSequence ||
        !isSameCompareEndpoint(snapshot, captureCompareEndpoint())) return
    diff.value = null
    dataDiff.value = null
    commonTables.value = null
    selectedTables.value = new Set()
    comparedEndpoint.value = null
    selectedTableName.value = ''
    selectedDataTableName.value = ''
    errorMessage.value = t('schemaDiff.compareFailed', { message: String(err) })
  } finally {
    if (requestSequence === compareSequence) {
      comparing.value = false
    }
  }
}

/** 数据模式第一步：拉取共有表清单，展示表选择面板 */
async function prepareDataCompare(snapshot?: CompareEndpointSnapshot) {
  const target = snapshot ?? captureCompareEndpoint()
  if (!target.sourceConnectionId || !target.sourceDatabase ||
      !target.targetConnectionId || !target.targetDatabase) return
  if (target.sourceConnectionId === target.targetConnectionId &&
      target.sourceDatabase === target.targetDatabase) {
    errorMessage.value = t('schemaDiff.sameDatabase')
    return
  }
  // 数据对比仅 MySQL：PG / SQLite 直接给出可读提示
  if (target.sourceUsesScopes || target.targetUsesScopes) {
    errorMessage.value = t('schemaDiff.dataMySqlOnly')
    return
  }

  const requestSequence = ++compareSequence
  comparing.value = true
  errorMessage.value = ''
  try {
    const tables = await dataBrowser.listCommonTables(
      target.sourceConnectionId,
      target.sourceDatabase,
      target.targetConnectionId,
      target.targetDatabase
    )
    if (requestSequence !== compareSequence ||
        !isSameCompareEndpoint(target, captureCompareEndpoint())) return
    commonTables.value = tables
    selectedTables.value = new Set()
    tableSearch.value = ''
    comparedEndpoint.value = target
  } catch (err) {
    if (requestSequence !== compareSequence ||
        !isSameCompareEndpoint(target, captureCompareEndpoint())) return
    commonTables.value = null
    selectedTables.value = new Set()
    comparedEndpoint.value = null
    errorMessage.value = t('schemaDiff.compareFailed', { message: String(err) })
  } finally {
    if (requestSequence === compareSequence) {
      comparing.value = false
    }
  }
}

/** 按已勾选的表执行数据对比 */
async function executeDataCompare() {
  const snapshot = comparedEndpoint.value ?? captureCompareEndpoint()
  if (!snapshot.sourceConnectionId || !snapshot.sourceDatabase ||
      !snapshot.targetConnectionId || !snapshot.targetDatabase) return
  const selected = [...selectedTables.value]
  if (selected.length === 0) {
    errorMessage.value = t('schemaDiff.selectAtLeastOneTable')
    return
  }

  const requestSequence = ++compareSequence
  comparing.value = true
  errorMessage.value = ''
  try {
    const result = await dataBrowser.compareTableData(
      snapshot.sourceConnectionId,
      snapshot.sourceDatabase,
      snapshot.targetConnectionId,
      snapshot.targetDatabase,
      selected,
      includeDeletes.value
    )
    if (requestSequence !== compareSequence ||
        !isSameCompareEndpoint(snapshot, captureCompareEndpoint())) return
    dataDiff.value = result
    comparedEndpoint.value = snapshot
    dataFilter.value = 'all'
    selectedDataTableName.value = result.tables[0]?.name ?? ''
  } catch (err) {
    if (requestSequence !== compareSequence ||
        !isSameCompareEndpoint(snapshot, captureCompareEndpoint())) return
    dataDiff.value = null
    selectedDataTableName.value = ''
    errorMessage.value = t('schemaDiff.compareFailed', { message: String(err) })
  } finally {
    if (requestSequence === compareSequence) {
      comparing.value = false
    }
  }
}

async function copyStatements(statements: string[], key: string) {
  if (statements.length === 0) return
  try {
    await navigator.clipboard.writeText(statements.join('\n'))
    copiedKey.value = key
    if (copiedTimer) clearTimeout(copiedTimer)
    copiedTimer = setTimeout(() => {
      copiedKey.value = ''
    }, 1500)
  } catch (err) {
    errorMessage.value = t('schemaDiff.copyFailed', { message: String(err) })
  }
}

function isDestructive(sql: string): boolean {
  return /\b(drop|modify|change|rename)\b/i.test(sql)
}

function hasDestructiveChange(statements: string[]): boolean {
  return statements.some(isDestructive)
}

function escapeHtml(text: string): string {
  return text
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
}

/** 预览 DDL 高亮：PG 先用 formatSql 统一格式并高亮双引号标识符，MySQL 保持原文 */
function highlightStatements(statements: string[]): string {
  if (statements.length === 0) return ''
  let sql = statements.join('\n')
  if (targetUsesScopes.value) sql = formatSql(sql)
  const tokens: string[] = []
  // 先把字符串/引号标识符抽成占位符，避免关键字/数字高亮破坏其内容
  const masked = sql.replace(/('(?:[^']|'')*'|"(?:[^"]|"")*"|`(?:[^`]|``)*`)/g, (match) => {
    tokens.push(match)
    return `\uE000${tokens.length - 1}\uE000`
  })
  let html = escapeHtml(masked)
  html = html.replace(
    /\b(CREATE|ALTER|DROP|TABLE|INDEX|VIEW|SCHEMA|ADD|COLUMN|CONSTRAINT|PRIMARY|KEY|UNIQUE|FOREIGN|REFERENCES|ON|DELETE|INSERT|INTO|VALUES|UPDATE|SET|WHERE|FROM|LIMIT|NOT|NULL|DEFAULT|USING|COMMENT|IS|RENAME|TO|TYPE|GENERATED|ALWAYS|IDENTITY|CASCADE|RESTRICT)\b/g,
    '<span class="sql-keyword">$1</span>'
  )
  html = html.replace(/\uE000(\d+)\uE000/g, (_, index: string) => {
    const token = tokens[Number(index)] ?? ''
    const cssClass = token.startsWith("'") ? 'sql-string' : 'sql-field'
    return `<span class="${cssClass}">${escapeHtml(token)}</span>`
  })
  return html
}

async function applyTableDiff() {
  const table = activeTable.value
  if (!table || table.statements.length === 0 || applying.value) return

  const endpoint = comparedEndpoint.value
  if (!endpoint || !isSameCompareEndpoint(endpoint, captureCompareEndpoint())) {
    rejectStaleApply()
    return
  }
  const appliedCompareSequence = compareSequence
  if (crossDatabaseApplyBlocked.value) {
    errorMessage.value = t('schemaDiff.crossDatabaseApplyUnsupported')
    return
  }

  // 仅破坏性操作（DROP/MODIFY/CHANGE/RENAME）才弹确认；纯新增直接执行
  if (hasDestructiveChange(table.statements)) {
    const confirmed = await confirmDanger({
      title: t('schemaDiff.applyConfirmTitle'),
      message: t('schemaDiff.applyConfirm', {
        table: table.name,
        count: table.statements.length,
        database: endpoint.targetDatabase
      }),
      confirmText: t('schemaDiff.apply'),
      requireAcknowledge: true
    })
    if (!confirmed) return
  }

  // 确认框打开期间端点可能已变化；即使切回原值，也必须重新比较后才能应用
  if (comparedEndpoint.value !== endpoint ||
      !isSameCompareEndpoint(endpoint, captureCompareEndpoint())) {
    rejectStaleApply()
    return
  }

  applying.value = true
  errorMessage.value = ''
  successMessage.value = ''
  try {
    const result = await dataBrowser.applySchemaDiff(
      endpoint.targetConnectionId,
      endpoint.targetDatabase,
      table.statements
    )
    if (result.failed_at != null) {
      errorMessage.value = t('schemaDiff.applyFailedAt', {
        applied: result.applied,
        failedAt: result.failed_at,
        error: result.error ?? ''
      })
    } else {
      successMessage.value = t('schemaDiff.applySuccess', { count: result.applied })
      showSuccess(t('schemaDiff.applySuccess', { count: result.applied }))
      // 同步成功后仍按本次比较的端点刷新；若期间已有新比较，则不得覆盖新视图
      if (comparedEndpoint.value === endpoint &&
          compareSequence === appliedCompareSequence &&
          isSameCompareEndpoint(endpoint, captureCompareEndpoint())) {
        await runCompare(endpoint)
      }
    }
  } catch (err) {
    errorMessage.value = t('schemaDiff.applyFailed', { message: String(err) })
  } finally {
    applying.value = false
  }
}

/* ============ 数据对比 ============ */

const hasResult = computed(() =>
  mode.value === 'structure' ? Boolean(diff.value) : Boolean(dataDiff.value)
)

/** 数据模式：已拉到共有表清单但尚未出结果时，显示表选择面板 */
const tableSelectorVisible = computed(
  () => mode.value === 'data' && commonTables.value !== null && !dataDiff.value
)

/** 可勾选的表：无公共列的表被跳过，不可勾选 */
const selectableCommonTables = computed(
  () => (commonTables.value ?? []).filter(t => !t.skipped)
)

const filteredCommonTables = computed(() => {
  const tables = commonTables.value ?? []
  const keyword = tableSearch.value.trim().toLowerCase()
  if (!keyword) return tables
  return tables.filter(t => t.name.toLowerCase().includes(keyword))
})

function toggleTableSelection(name: string, checked: boolean) {
  const next = new Set(selectedTables.value)
  if (checked) {
    next.add(name)
  } else {
    next.delete(name)
  }
  selectedTables.value = next
}

function selectAllCommonTables(all: boolean) {
  selectedTables.value = all
    ? new Set(selectableCommonTables.value.map(t => t.name))
    : new Set()
}

const resultTargetDatabase = computed(() =>
  mode.value === 'structure'
    ? diff.value?.target_database ?? ''
    : dataDiff.value?.target_database ?? ''
)

const dataFilterTabs = computed(() => {
  if (!dataDiff.value) return []
  const tables = dataDiff.value.tables
  const count = (pred: (t: DataTableDiff) => boolean) => tables.filter(pred).length
  return [
    { key: 'all' as const, label: t('common.all'), count: tables.length },
    { key: 'insert' as const, label: t('schemaDiff.insertRows'), count: count(t => t.inserted_rows > 0) },
    { key: 'update' as const, label: t('schemaDiff.updateRows'), count: count(t => t.updated_rows > 0) },
    { key: 'delete' as const, label: t('schemaDiff.deleteRows'), count: count(t => t.deleted_rows > 0) },
    { key: 'skipped' as const, label: t('schemaDiff.skipped'), count: count(t => Boolean(t.skipped_reason)) }
  ]
})

const filteredDataTables = computed(() => {
  if (!dataDiff.value) return []
  const tables = dataDiff.value.tables
  switch (dataFilter.value) {
    case 'insert': return tables.filter(t => t.inserted_rows > 0)
    case 'update': return tables.filter(t => t.updated_rows > 0)
    case 'delete': return tables.filter(t => t.deleted_rows > 0)
    case 'skipped': return tables.filter(t => Boolean(t.skipped_reason))
    default: return tables
  }
})

const activeDataTable = computed(() => {
  const tables = filteredDataTables.value
  return tables.find(t => t.name === selectedDataTableName.value) ?? tables[0] ?? null
})

// 表列表键盘导航：上下方向键切换当前表并滚动到可视区域
const { handleKeydown: handleStructureListKeydown } = useListKeyboardNav({
  itemSelector: '.table-item',
  getItems: () => Array.from(structureListRef.value?.querySelectorAll<HTMLElement>('.table-item') ?? []),
  getActiveIndex: () => filteredTables.value.findIndex(table => table.name === activeTable.value?.name),
  onActivate: (index) => {
    const table = filteredTables.value[index]
    if (table) selectedTableName.value = table.name
  },
})

const { handleKeydown: handleDataListKeydown } = useListKeyboardNav({
  itemSelector: '.table-item',
  getItems: () => Array.from(dataListRef.value?.querySelectorAll<HTMLElement>('.table-item') ?? []),
  getActiveIndex: () => filteredDataTables.value.findIndex(table => table.name === activeDataTable.value?.name),
  onActivate: (index) => {
    const table = filteredDataTables.value[index]
    if (table) selectedDataTableName.value = table.name
  },
})

// 数据对比前的表选择清单：方向键在复选框间移动焦点（空格由原生复选框切换勾选）
const { handleKeydown: handleSelectorListKeydown } = useListKeyboardNav({
  itemSelector: '.selector-item',
  getItems: () => Array.from(selectorListRef.value?.querySelectorAll<HTMLElement>('.selector-item') ?? []),
  getFocusTarget: (item) => item.querySelector<HTMLElement>('input[type="checkbox"]'),
})

const dataStatements = computed(() => {
  if (!dataDiff.value) return []
  return dataDiff.value.tables.flatMap(dataTableStatements)
})

/** 可一键应用的表语句组：跳过表不参与 */
const dataGroups = computed<DataApplyGroup[]>(() => {
  if (!dataDiff.value) return []
  return dataDiff.value.tables
    .filter(t => !t.skipped_reason)
    .map(t => ({ table: t.name, statements: dataTableStatements(t) }))
    .filter(group => group.statements.length > 0)
})

function dataTableStatements(table: DataTableDiff): string[] {
  return [...table.insert_statements, ...table.update_statements, ...table.delete_statements]
}

/** 明细预览截断：避免上千行语句撑爆 DOM；复制按钮可获取全部 */
const PREVIEW_LIMIT = 100
function previewStatements(statements: string[]): string[] {
  if (statements.length <= PREVIEW_LIMIT) return statements
  return [...statements.slice(0, PREVIEW_LIMIT), `-- … +${statements.length - PREVIEW_LIMIT}`]
}

/** 应用数据差异：按表分事务，失败回滚该表并定位报错 */
async function applyDataGroups(groups: DataApplyGroup[]) {
  if (groups.length === 0 || applyingData.value) return
  const endpoint = comparedEndpoint.value
  if (!endpoint || !isSameCompareEndpoint(endpoint, captureCompareEndpoint())) {
    rejectStaleApply()
    return
  }
  const appliedCompareSequence = compareSequence
  if (crossDatabaseApplyBlocked.value) {
    errorMessage.value = t('schemaDiff.crossDatabaseApplyUnsupported')
    return
  }

  // 数据应用始终确认：DML 直接改目标库数据，且删除组不可逆
  const totalStatements = groups.reduce((sum, group) => sum + group.statements.length, 0)
  const confirmed = await confirmDanger({
    title: t('schemaDiff.applyDataConfirmTitle'),
    message: t('schemaDiff.applyDataConfirm', {
      count: totalStatements,
      tables: groups.length,
      database: endpoint.targetDatabase
    }),
    confirmText: t('schemaDiff.apply'),
    requireAcknowledge: true
  })
  if (!confirmed) return

  if (comparedEndpoint.value !== endpoint ||
      !isSameCompareEndpoint(endpoint, captureCompareEndpoint())) {
    rejectStaleApply()
    return
  }

  applyingData.value = true
  errorMessage.value = ''
  successMessage.value = ''
  try {
    const result = await dataBrowser.applyDataDiff(
      endpoint.targetConnectionId,
      endpoint.targetDatabase,
      groups
    )
    if (result.failed_table) {
      errorMessage.value = t('schemaDiff.applyDataFailedAt', {
        applied: result.applied,
        table: result.failed_table,
        failedAt: result.failed_at ?? 0,
        error: result.error ?? ''
      })
    } else {
      successMessage.value = t('schemaDiff.applyDataSuccess', { count: result.applied })
      showSuccess(t('schemaDiff.applyDataSuccess', { count: result.applied }))
      // 应用成功后按本次比较的端点与已选表刷新；若期间已有新比较，则不得覆盖新视图
      if (comparedEndpoint.value === endpoint &&
          compareSequence === appliedCompareSequence &&
          isSameCompareEndpoint(endpoint, captureCompareEndpoint())) {
        await executeDataCompare()
      }
    }
  } catch (err) {
    errorMessage.value = t('schemaDiff.applyDataFailed', { message: String(err) })
  } finally {
    applyingData.value = false
  }
}
</script>

<style scoped>
.schema-diff {
  display: flex;
  flex-direction: column;
  height: 100%;
  min-height: 0;
  background: var(--surface-default);
  color: var(--text-primary);
}

/* 头部 */
.diff-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: var(--space-4);
  padding: var(--space-4) var(--space-5);
  border-bottom: 1px solid var(--border-subtle);
  flex-shrink: 0;
}

.header-title {
  display: flex;
  align-items: center;
  gap: var(--space-3);
  min-width: 0;
}

.title-icon {
  color: var(--brand-500);
}

.header-title h2 {
  margin: 0;
  font-size: var(--text-lg);
  font-weight: var(--font-semibold);
  white-space: nowrap;
}

.header-hint {
  font-size: var(--text-xs);
  color: var(--text-tertiary);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.icon-btn {
  display: flex;
  align-items: center;
  justify-content: center;
  width: 28px;
  height: 28px;
  border: none;
  border-radius: var(--radius-md);
  background: transparent;
  color: var(--text-secondary);
  cursor: pointer;
  transition: var(--transition-all);
  flex-shrink: 0;
}

.icon-btn:hover {
  background: var(--surface-hover);
  color: var(--text-primary);
}

/* 选择区 */
.compare-bar {
  display: flex;
  align-items: flex-end;
  gap: var(--space-3);
  padding: var(--space-4) var(--space-5);
  border-bottom: 1px solid var(--border-subtle);
  flex-shrink: 0;
}

.endpoint {
  flex: 1;
  min-width: 0;
}

.endpoint-label {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  margin-bottom: var(--space-2);
  font-size: var(--text-xs);
  color: var(--text-secondary);
}

.dot {
  width: 8px;
  height: 8px;
  border-radius: 50%;
}

.dot-source {
  background: var(--success-500);
}

.dot-target {
  background: var(--warning-500);
}

.endpoint-fields {
  display: grid;
  grid-template-columns: 1fr 1fr;
  gap: var(--space-2);
}

.swap-btn {
  display: flex;
  align-items: center;
  justify-content: center;
  width: 36px;
  height: 36px;
  margin-bottom: 2px;
  border: 1px solid var(--border-default);
  border-radius: var(--radius-md);
  background: var(--surface-default);
  color: var(--text-secondary);
  cursor: pointer;
  transition: var(--transition-all);
  flex-shrink: 0;
}

.swap-btn:hover {
  border-color: var(--brand-400);
  color: var(--brand-500);
  background: var(--surface-hover);
}

/* 模式切换 */
.mode-bar {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: var(--space-3);
  padding: var(--space-3) var(--space-5);
  border-bottom: 1px solid var(--border-subtle);
  flex-shrink: 0;
}

.mode-tabs {
  display: flex;
  gap: 2px;
  padding: 2px;
  border: 1px solid var(--border-default);
  border-radius: var(--radius-md);
  background: var(--surface-hover);
}

.mode-tab {
  display: flex;
  align-items: center;
  gap: var(--space-1);
  padding: var(--space-1) var(--space-4);
  border: none;
  border-radius: calc(var(--radius-md) - 2px);
  background: transparent;
  color: var(--text-secondary);
  font-size: var(--text-sm);
  cursor: pointer;
  transition: var(--transition-all);
}

.mode-tab:hover {
  color: var(--text-primary);
}

.mode-tab.active {
  background: var(--surface-default);
  color: var(--brand-500);
  font-weight: var(--font-medium);
}

.delete-toggle {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  font-size: var(--text-sm);
  color: var(--text-secondary);
  cursor: pointer;
  user-select: none;
}

.delete-toggle input {
  accent-color: var(--error-500);
}

.row-counts {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  flex-shrink: 0;
  font-size: var(--text-xs);
  font-variant-numeric: tabular-nums;
}

.row-counts .count.added {
  color: var(--success-500);
}

.row-counts .count.changed {
  color: var(--warning-500, #f59e0b);
}

.row-counts .count.removed {
  color: var(--error-500);
}

/* 表选择面板 */
.table-selector {
  display: flex;
  flex-direction: column;
  flex: 1;
  min-height: 0;
  margin: var(--space-4) var(--space-5);
  border: 1px solid var(--border-subtle);
  border-radius: var(--radius-md);
  background: var(--surface-default);
}

.selector-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: var(--space-3);
  padding: var(--space-3) var(--space-4);
  border-bottom: 1px solid var(--border-subtle);
  flex-shrink: 0;
}

.selector-title {
  display: flex;
  align-items: baseline;
  gap: var(--space-3);
  min-width: 0;
}

.selector-title h3 {
  margin: 0;
  font-size: var(--text-base);
  font-weight: var(--font-semibold);
  white-space: nowrap;
}

.selector-hint {
  font-size: var(--text-xs);
  color: var(--text-tertiary);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.selector-tools {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  flex-shrink: 0;
}

.selector-search {
  width: 180px;
  padding: 4px 8px;
  border: 1px solid var(--border-default);
  border-radius: var(--radius-md);
  background: var(--surface-default);
  color: var(--text-primary);
  font-size: var(--text-sm);
}

.selector-search:focus {
  outline: none;
  border-color: var(--brand-400);
}

.selector-list {
  flex: 1;
  min-height: 0;
  overflow-y: auto;
  padding: var(--space-2) var(--space-4);
}

.selector-item {
  display: flex;
  align-items: center;
  gap: var(--space-3);
  padding: var(--space-1) 0;
  font-size: var(--text-sm);
  cursor: pointer;
  user-select: none;
}

.selector-item.disabled {
  opacity: 0.5;
  cursor: not-allowed;
}

.selector-name {
  flex: 1;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  color: var(--text-primary);
}

.selector-rows {
  flex-shrink: 0;
  font-size: var(--text-xs);
  color: var(--text-tertiary);
  font-variant-numeric: tabular-nums;
}

.selector-footer {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: var(--space-3) var(--space-4);
  border-top: 1px solid var(--border-subtle);
  flex-shrink: 0;
  font-size: var(--text-sm);
  color: var(--text-secondary);
}

/* 数据模式的「刷新表清单」：固定浅色实底 + 深色文字，暗色主题下也能从面板中凸显出来 */
.refresh-btn {
  background: #F0F2F5;
  color: #202227;
}

.refresh-btn:hover:not(:disabled) {
  background: #E5E8EE;
  color: #202227;
}

/* 错误提示 */
.diff-error {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  margin: var(--space-3) var(--space-5) 0;
  padding: var(--space-2) var(--space-3);
  border: 1px solid var(--error-500);
  border-radius: var(--radius-md);
  background: rgba(239, 68, 68, 0.08);
  color: var(--error-500);
  font-size: var(--text-sm);
}

.scope-hint {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  margin: var(--space-3) var(--space-5) 0;
  padding: var(--space-2) var(--space-3);
  border: 1px solid var(--border-color);
  border-radius: var(--radius-md);
  background: var(--surface-hover);
  color: var(--text-secondary);
  font-size: var(--text-sm);
}

.scope-warning {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  margin: var(--space-3) var(--space-5) 0;
  padding: var(--space-2) var(--space-3);
  border: 1px solid var(--warning-500, #f59e0b);
  border-radius: var(--radius-md);
  background: rgba(245, 158, 11, 0.08);
  color: var(--warning-500, #b45309);
  font-size: var(--text-sm);
}

.diff-success {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  margin: var(--space-3) var(--space-5) 0;
  padding: var(--space-2) var(--space-3);
  border: 1px solid var(--success-500);
  border-radius: var(--radius-md);
  background: rgba(16, 185, 129, 0.08);
  color: var(--success-500);
  font-size: var(--text-sm);
}

/* 空状态 */
.diff-empty {
  flex: 1;
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  gap: var(--space-2);
  color: var(--text-tertiary);
  font-size: var(--text-sm);
  min-height: 0;
}

.diff-empty.compact {
  flex: 1;
  gap: var(--space-3);
}

.diff-empty p {
  margin: 0;
  color: var(--text-secondary);
  font-size: var(--text-base);
}

.empty-icon {
  color: var(--border-strong);
}

.empty-icon.success {
  color: var(--success-500);
}

/* 概览 */
.summary-bar {
  display: flex;
  align-items: center;
  gap: var(--space-5);
  padding: var(--space-3) var(--space-5);
  border-bottom: 1px solid var(--border-subtle);
  flex-shrink: 0;
  flex-wrap: wrap;
}

.summary-group {
  display: flex;
  align-items: center;
  gap: var(--space-2);
}

.summary-label {
  font-size: var(--text-xs);
  color: var(--text-tertiary);
}

.summary-chip {
  padding: 2px 8px;
  border-radius: 999px;
  font-size: var(--text-xs);
  white-space: nowrap;
}

.summary-chip.added {
  background: rgba(16, 185, 129, 0.12);
  color: var(--success-500);
}

.summary-chip.changed {
  background: rgba(245, 158, 11, 0.12);
  color: var(--warning-500);
}

.summary-chip.removed {
  background: rgba(239, 68, 68, 0.12);
  color: var(--error-500);
}

.summary-bar .btn {
  margin-left: auto;
}

/* 主体 */
.diff-main {
  flex: 1;
  display: flex;
  min-height: 0;
}

.table-list {
  width: 280px;
  flex-shrink: 0;
  display: flex;
  flex-direction: column;
  border-right: 1px solid var(--border-subtle);
  min-height: 0;
}

.filter-tabs {
  display: flex;
  gap: var(--space-1);
  padding: var(--space-2) var(--space-3);
  border-bottom: 1px solid var(--border-subtle);
  flex-shrink: 0;
}

.filter-tab {
  flex: 1;
  padding: var(--space-1) var(--space-2);
  border: none;
  border-radius: var(--radius-sm);
  background: transparent;
  color: var(--text-secondary);
  font-size: var(--text-xs);
  cursor: pointer;
  transition: var(--transition-all);
  white-space: nowrap;
}

.filter-tab:hover {
  background: var(--surface-hover);
}

.filter-tab.active {
  background: var(--selected-fill);
  color: var(--brand-500);
  font-weight: var(--font-medium);
}

.table-items {
  flex: 1;
  overflow-y: auto;
  padding: var(--space-2);
}

.table-item {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: var(--space-2);
  padding: var(--space-2) var(--space-3);
  border-radius: var(--radius-md);
  cursor: pointer;
  border-left: 2px solid transparent;
  transition: var(--transition-all);
}

.table-item:hover {
  background: var(--surface-hover);
}

.table-item.active {
  background: var(--hover-fill);
  border-left-color: var(--brand-500);
}

.table-name {
  font-size: var(--text-sm);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.list-empty {
  padding: var(--space-4);
  text-align: center;
  color: var(--text-tertiary);
  font-size: var(--text-xs);
}

/* 徽标 */
.badge {
  padding: 1px 8px;
  border-radius: 999px;
  font-size: var(--text-xs);
  flex-shrink: 0;
  white-space: nowrap;
}

.badge.small {
  padding: 0 6px;
  font-size: 11px;
}

.badge.added {
  background: rgba(16, 185, 129, 0.12);
  color: var(--success-500);
}

.badge.changed {
  background: rgba(245, 158, 11, 0.12);
  color: var(--warning-500);
}

.badge.removed {
  background: rgba(239, 68, 68, 0.12);
  color: var(--error-500);
}

/* 明细 */
.detail-pane {
  flex: 1;
  display: flex;
  flex-direction: column;
  min-width: 0;
  min-height: 0;
}

.detail-header {
  display: flex;
  align-items: center;
  gap: var(--space-3);
  padding: var(--space-3) var(--space-4);
  border-bottom: 1px solid var(--border-subtle);
  flex-shrink: 0;
}

.detail-header h3 {
  margin: 0;
  font-size: var(--text-base);
  font-weight: var(--font-semibold);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.detail-actions {
  margin-left: auto;
  display: flex;
  align-items: center;
  gap: var(--space-2);
}

.detail-body {
  flex: 1;
  overflow-y: auto;
  padding: var(--space-4);
  display: flex;
  flex-direction: column;
  gap: var(--space-5);
}

.diff-section h4 {
  margin: 0 0 var(--space-2);
  font-size: var(--text-xs);
  font-weight: var(--font-medium);
  color: var(--text-tertiary);
  text-transform: uppercase;
  letter-spacing: 0.04em;
}

.diff-row {
  display: flex;
  align-items: flex-start;
  gap: var(--space-2);
  padding: var(--space-2) var(--space-3);
  border-radius: var(--radius-md);
  font-size: var(--text-sm);
}

.diff-row:nth-child(even) {
  background: var(--bg-secondary);
}

.row-name {
  font-family: var(--font-mono, monospace);
  font-weight: var(--font-medium);
  flex-shrink: 0;
}

.row-detail {
  color: var(--text-secondary);
  font-size: var(--text-xs);
  line-height: 1.6;
  word-break: break-word;
}

/* 数据转换风险提示：只读检测，提醒先清理目标库存量数据 */
.data-risk-banner {
  display: flex;
  align-items: flex-start;
  gap: var(--space-2);
  padding: var(--space-2) var(--space-3);
  border: 1px solid var(--warning-500);
  border-radius: var(--radius-md);
  background: color-mix(in srgb, var(--warning-500) 10%, transparent);
  color: var(--text-primary);
  font-size: var(--text-xs);
  line-height: 1.6;
}

.data-risk-banner svg {
  flex-shrink: 0;
  margin-top: 2px;
  color: var(--warning-500);
}

.risk-badge {
  flex-shrink: 0;
  padding: 0 6px;
  border-radius: var(--radius-xs);
  font-size: 10px;
  line-height: 16px;
  color: var(--warning-500);
  background: color-mix(in srgb, var(--warning-500) 14%, transparent);
  white-space: nowrap;
  cursor: help;
}

.statement-block {
  margin: 0;
  padding: var(--space-3) var(--space-4);
  border: 1px solid var(--border-subtle);
  border-radius: var(--radius-md);
  background: var(--bg-secondary);
  font-family: var(--font-mono, monospace);
  font-size: var(--text-xs);
  line-height: 1.7;
  white-space: pre-wrap;
  word-break: break-word;
  overflow-x: auto;
}

/* DDL 预览高亮 */
.statement-block :deep(.sql-keyword) {
  color: var(--brand-500);
  font-weight: 600;
}

.statement-block :deep(.sql-string) {
  color: var(--success-500);
}

.statement-block :deep(.sql-field) {
  color: var(--info-500, #3b82f6);
}

/* 底部 */
.diff-footer {  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: var(--space-4);
  padding: var(--space-3) var(--space-5);
  border-top: 1px solid var(--border-subtle);
  flex-shrink: 0;
}

.footer-hint {
  font-size: var(--text-xs);
  color: var(--text-tertiary);
}

.footer-hint code {
  padding: 1px 5px;
  border-radius: var(--radius-sm);
  background: var(--bg-secondary);
  font-family: var(--font-mono, monospace);
  color: var(--text-secondary);
}
</style>
