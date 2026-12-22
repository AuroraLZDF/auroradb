<template>
  <div ref="treeRef" class="connection-databases" role="group" @keydown="handleTreeKeydown">
    <div
      v-for="db in visibleDatabases"
      :key="db.name"
      class="database-item"
      :class="{ 
        active: selectedDatabase === `${connectionId}.${db.name}`, 
        opened: activeDatabases.has(`${connectionId}.${db.name}`),
        'viewing-info': selectedInfoType === 'database' && selectedInfoData.connectionId === connectionId && selectedInfoData.database === db.name 
      }"
    >
      <div
        class="database-header"
        role="treeitem"
        tabindex="0"
        data-nav-kind="database"
        :data-db="db.name"
        :aria-selected="selectedDatabase === `${connectionId}.${db.name}`"
        :aria-expanded="isDbExpanded(db.name)"
        :aria-label="db.name"
        @click="emit('selectDatabase', db.name)"
        @keydown.enter.prevent="emit('selectDatabase', db.name)"
        @keydown.space.prevent="emit('dblclickDatabase', db.name)"
        @dblclick="emit('dblclickDatabase', db.name)"
        @contextmenu.prevent="emit('showDatabaseMenu', $event, db.name)"
      >
        <span
          v-if="isDbOpened(db.name) && !filtering"
          class="expand-icon db-expand"
          role="button"
          :title="isDbExpanded(db.name) ? t('tree.collapseDatabase') : t('tree.expandDatabase')"
          @click.stop="emit('toggleDatabaseExpand', db.name)"
        >
          <component :is="isDbExpanded(db.name) ? ChevronDown : ChevronRight" :size="12" />
        </span>
        <Database class="database-icon" :size="14" />
        <span class="database-name">{{ db.name }}</span>
      </div>

      <!-- 已打开的数据库显示 Tables/Views/Functions（折叠后仅保留库行） -->
      <div v-if="isDbExpanded(db.name)" class="object-categories">
        <div
          v-for="category in visibleCategories"
          :key="category.type"
          class="category-item"
          :class="{ expanded: isCategoryExpanded(db.name, category.type) }"
        >
          <div
            class="category-header"
            role="treeitem"
            tabindex="0"
            data-nav-kind="category"
            :aria-expanded="isCategoryExpanded(db.name, category.type)"
            :aria-label="category.label"
            @click="emit('toggleCategory', db.name, category.type)"
            @keydown.enter.prevent="emit('toggleCategory', db.name, category.type)"
            @keydown.space.prevent="emit('toggleCategory', db.name, category.type)"
          >
            <span class="expand-icon">
              <component :is="isCategoryExpanded(db.name, category.type) ? ChevronDown : ChevronRight" :size="12" />
            </span>
            <component :is="category.icon" class="category-icon" :size="12" />
            <span class="category-name">{{ category.label }}</span>
          </div>

          <!-- 表列表 -->
          <div v-if="category.type === 'tables' && isCategoryExpanded(db.name, category.type)" class="object-list">
            <div
              v-for="table in visibleTables(db.name)"
              :key="table.name"
              class="object-item"
              role="treeitem"
              tabindex="0"
              data-nav-kind="table"
              :data-db="db.name"
              :data-table="table.name"
              :aria-selected="selectedTable === `${connectionId}.${db.name}.${table.name}`"
              :class="{
                active: selectedTable === `${connectionId}.${db.name}.${table.name}`,
                'viewing-structure': selectedInfoType === 'table' && selectedInfoData.tableName === table.name
              }"
              @click="emit('selectTable', db.name, table.name)"
              @keydown.enter.prevent="emit('dblclickTable', db.name, table.name)"
              @dblclick="emit('dblclickTable', db.name, table.name)"
              @contextmenu.prevent="emit('showTableMenu', $event, db.name, table.name)"
              :title="t('tree.tableHint')"
            >
              <Table2 class="object-icon" :size="12" />
              <span class="object-name">{{ table.name }}</span>
            </div>
          </div>

          <!-- 视图 / 存储过程 / 函数 / 触发器 / 事件：双击打开创建语句 -->
          <div
            v-else-if="category.objectType && isCategoryExpanded(db.name, category.type)"
            class="object-list"
          >
            <div
              v-for="object in objectsOfType(db.name, category.objectType)"
              :key="object.id"
              class="object-item"
              role="treeitem"
              tabindex="0"
              data-nav-kind="object"
              :data-db="db.name"
              :data-object-type="category.objectType"
              :data-object-name="object.name"
              :aria-label="object.name"
              :title="object.name"
              @click="emit('selectObject', db.name, object)"
              @keydown.enter.prevent="emit('dblclickObject', db.name, object)"
              @dblclick="emit('dblclickObject', db.name, object)"
            >
              <component :is="category.icon" class="object-icon" :size="12" />
              <span class="object-name">{{ object.name }}</span>
            </div>
            <div
              v-if="objectsOfType(db.name, category.objectType).length === 0"
              class="object-empty"
            >{{ t('tree.noObjects') }}</div>
          </div>
        </div>
      </div>
    </div>

    <!-- 新建数据库入口 -->
    <div class="database-item new-database" @click="emit('newDatabase')">
      <Plus class="database-icon" :size="14" />
      <span class="database-name">{{ t('app.newDatabase') }}</span>
    </div>
  </div>
</template>

<script setup lang="ts">
import { computed, ref } from 'vue'
import { Table2, Database, LayoutGrid, Wrench, Cog, Zap, CalendarClock, ChevronDown, ChevronRight, Plus } from 'lucide-vue-next'
import type { DatabaseObject } from '@/stores/dataBrowser'
import type { DriverKind } from '@/stores/savedConnections'
import { t } from '@/i18n'
import { useListKeyboardNav } from '@/composables/useListKeyboardNav'

/** 各驱动支持的对象分类：SQLite 无函数/存储过程/事件，PG 无事件，避免渲染恒为空的文件夹 */
const CATEGORIES_BY_DRIVER: Record<DriverKind, readonly string[]> = {
  mysql: ['tables', 'views', 'functions', 'procedures', 'triggers', 'events'],
  postgres: ['tables', 'views', 'functions', 'procedures', 'triggers'],
  sqlite: ['tables', 'views', 'triggers'],
}

interface Props {
  connectionId: string
  databases: DatabaseObject[]
  expandedCategories: Set<string>
  expandedDatabases: Set<string>
  activeDatabases: Set<string>
  selectedDatabase: string
  selectedTable: string
  selectedInfoType: string | null
  selectedInfoData: Record<string, unknown>
  connectionDatabaseTables: Record<string, DatabaseObject[]>
  /** 侧边栏过滤关键字：非空时只展示命中的库/表，并临时展开 */
  filter?: string
  /** 连接驱动：决定展示哪些对象分类，缺省按 mysql 处理 */
  driver?: DriverKind
}

const props = defineProps<Props>()

const objectCategories = computed(() => {
  const allowed = CATEGORIES_BY_DRIVER[props.driver ?? 'mysql']
  return ([
    { type: 'tables', label: t('tree.tables'), icon: Table2, objectType: '' },
    { type: 'views', label: t('tree.views'), icon: LayoutGrid, objectType: 'View' },
    { type: 'functions', label: t('tree.functions'), icon: Wrench, objectType: 'Function' },
    { type: 'procedures', label: t('tree.procedures'), icon: Cog, objectType: 'Procedure' },
    { type: 'triggers', label: t('tree.triggers'), icon: Zap, objectType: 'Trigger' },
    { type: 'events', label: t('tree.events'), icon: CalendarClock, objectType: 'Event' },
  ] as const).filter(category => allowed.includes(category.type))
})

const emit = defineEmits<{
  selectDatabase: [dbName: string]
  dblclickDatabase: [dbName: string]
  showDatabaseMenu: [event: MouseEvent, dbName: string]
  toggleDatabaseExpand: [dbName: string]
  toggleCategory: [dbName: string, categoryType: string]
  selectTable: [dbName: string, tableName: string]
  dblclickTable: [dbName: string, tableName: string]
  showTableMenu: [event: MouseEvent, dbName: string, tableName: string]
  selectObject: [dbName: string, object: DatabaseObject]
  dblclickObject: [dbName: string, object: DatabaseObject]
  newDatabase: []
}>()

// 过滤：命中库名 → 展示该库全部表；仅命中表名 → 只展示命中的表
const keyword = computed(() => (props.filter ?? '').trim().toLowerCase())
const filtering = computed(() => keyword.value.length > 0)

function tablesOf(dbName: string): DatabaseObject[] {
  return (props.connectionDatabaseTables[dbName] || []).filter(item => item.object_type === 'Table')
}

function visibleTables(dbName: string): DatabaseObject[] {
  if (!filtering.value || dbName.toLowerCase().includes(keyword.value)) return tablesOf(dbName)
  return tablesOf(dbName).filter(table => table.name.toLowerCase().includes(keyword.value))
}

/** 按对象类型取出视图/存储过程/函数/触发器/事件 */
function objectsOfType(dbName: string, objectType: string): DatabaseObject[] {
  return (props.connectionDatabaseTables[dbName] || []).filter(
    item => item.object_type === objectType
  )
}

const visibleDatabases = computed(() => {
  if (!filtering.value) return props.databases
  return props.databases.filter(
    db => db.name.toLowerCase().includes(keyword.value) || visibleTables(db.name).length > 0
  )
})

// 过滤时只保留「表」分类，并强制展开，避免出现空的其他分类
const visibleCategories = computed(() =>
  filtering.value ? objectCategories.value.filter(c => c.type === 'tables') : objectCategories.value
)

function isDbOpened(dbName: string): boolean {
  if (filtering.value) return true
  return props.activeDatabases.has(`${props.connectionId}.${dbName}`)
}

// 已打开的数据库还可折叠其下分类；过滤时强制展开以展示命中结果
function isDbExpanded(dbName: string): boolean {
  if (filtering.value) return true
  const key = `${props.connectionId}.${dbName}`
  return props.activeDatabases.has(key) && props.expandedDatabases.has(key)
}

function isCategoryExpanded(dbName: string, categoryType: string): boolean {
  if (filtering.value) return true
  return props.expandedCategories.has(`${props.connectionId}.${dbName}.${categoryType}`)
}

// 侧栏树键盘导航：上下方向键依次移动数据库 / 分类 / 表 / 对象
const treeRef = ref<HTMLElement | null>(null)
const { handleKeydown: handleTreeKeydown } = useListKeyboardNav({
  itemSelector: '.database-header, .category-header, .object-item',
  getItems: () => Array.from(
    treeRef.value?.querySelectorAll<HTMLElement>('.database-header, .category-header, .object-item') ?? []
  ),
  onActivate: (_index, item) => {
    const kind = item.dataset.navKind
    const dbName = item.dataset.db
    if (!dbName) return
    if (kind === 'database') {
      emit('selectDatabase', dbName)
    } else if (kind === 'table' && item.dataset.table) {
      emit('selectTable', dbName, item.dataset.table)
    } else if (kind === 'object' && item.dataset.objectName) {
      const object = (props.connectionDatabaseTables[dbName] || []).find(
        o => o.name === item.dataset.objectName && o.object_type === item.dataset.objectType
      )
      if (object) emit('selectObject', dbName, object)
    }
  },
})
</script>

<style scoped>
.connection-databases {
  margin-left: var(--space-5);
  margin-top: var(--space-1);
  user-select: none;
  -webkit-user-select: none;
}

.database-item {
  margin-bottom: var(--space-1);
}

.database-item.active > .database-header {
  background: var(--surface-subtle);
}

.database-item.opened > .database-header {
  /* 展开的数据库：深蓝底白字，硬朗方形 */
  background: var(--brand-500);
  color: #fff;
  border-radius: 0;
}

.database-item.opened > .database-header:hover {
  background: var(--brand-600);
}

.database-item.opened > .database-header .database-name {
  color: #fff;
  font-weight: var(--font-medium);
}

.database-header {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  padding: var(--space-1) var(--space-2);
  border-radius: 0;
  cursor: pointer;
  font-size: var(--text-sm);
  transition: background var(--duration-fast);
  /* 双击展开数据库时不要选中库名文字 */
  user-select: none;
  -webkit-user-select: none;
}

.database-header:hover {
  background: var(--surface-hover);
}

/* 新建数据库入口：弱化为次要操作 */
.new-database {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  padding: var(--space-2);
  border-radius: 0;
  cursor: pointer;
  font-size: var(--text-sm);
  color: var(--text-tertiary);
  transition: background var(--duration-fast);
}

.new-database:hover {
  background: var(--surface-hover);
  color: var(--brand-500);
}

.database-icon {
  color: var(--text-tertiary);
  flex-shrink: 0;
}

/* 展开的数据库底色为亮蓝，图标随白色文字 */
.database-item.opened > .database-header .database-icon {
  color: #fff;
}

.database-name {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.object-categories {
  margin-left: var(--space-4);
  margin-top: var(--space-1);
}

.category-item {
  margin-bottom: var(--space-1);
}

.category-header {
  display: flex;
  align-items: center;
  gap: var(--space-1);
  padding: var(--space-1);
  cursor: pointer;
  border-radius: 0;
  transition: background var(--duration-fast);
}

.category-header:hover {
  background: var(--surface-hover);
}

.category-icon {
  color: var(--text-tertiary);
  flex-shrink: 0;
}

.category-name {
  font-size: var(--text-xs);
  color: var(--text-secondary);
}

.object-list {
  margin-left: var(--space-4);
}

.object-item {
  display: flex;
  align-items: center;
  gap: var(--space-1);
  padding: var(--space-1) var(--space-2);
  cursor: pointer;
  border-radius: 0;
  font-size: var(--text-xs);
  transition: background var(--duration-fast);
}

.object-item:hover {
  background: var(--surface-hover);
}

.object-item.active {
  background: var(--surface-subtle);
  color: var(--text-primary);
}

.object-icon {
  color: var(--text-tertiary);
  flex-shrink: 0;
}

.object-name {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.object-empty {
  padding: var(--space-1) var(--space-2);
  font-size: var(--text-xs);
  color: var(--text-tertiary);
}

.expand-icon {
  width: 16px;
  height: 16px;
  color: var(--text-tertiary);
  flex-shrink: 0;
  display: flex;
  align-items: center;
  justify-content: center;
}

.db-expand {
  cursor: pointer;
  margin-left: calc(var(--space-1) * -1);
}

.db-expand:hover {
  color: var(--text-primary);
}
</style>
