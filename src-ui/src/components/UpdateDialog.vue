<template>
  <div class="update-dialog">
    <div class="dialog-header">
      <div class="header-title">
        <Download :size="18" class="title-icon" />
        <h2>{{ t('header.updateDialogTitle', { current: currentVersionLabel, next: nextVersionLabel }) }}</h2>
      </div>
      <button
        class="icon-btn"
        :title="t('common.close')"
        :disabled="updateStore.busy"
        @click="emit('close')"
        :aria-label="t('common.close')"
      >
        <X :size="18" />
      </button>
    </div>

    <div class="dialog-body">
      <!-- 更新说明：release body 纯文本展示（插值自动转义，不做 v-html） -->
      <template v-if="updateStore.releaseNotes">
        <div class="notes-title">{{ t('header.updateNotesTitle') }}</div>
        <div class="release-notes">{{ updateStore.releaseNotes }}</div>
      </template>

      <!-- 下载进度 -->
      <div v-if="updateStore.status === 'downloading'" class="progress-area">
        <div class="progress-bar">
          <div
            class="progress-fill"
            :style="{ width: `${updateStore.progress ?? 0}%` }"
          ></div>
        </div>
        <div class="progress-text">
          <template v-if="updateStore.progress !== null">
            {{ t('store.downloadingProgress', { progress: updateStore.progress }) }}
          </template>
          <template v-else>
            {{ formatBytes(updateStore.downloaded) }}
          </template>
        </div>
      </div>

      <!-- 安装中 / 下载安装包完成提示 -->
      <div v-if="updateStore.status === 'installing'" class="installing-row">
        <RefreshCw class="spinning" :size="15" />
        <span>{{ t('header.updateInstalling') }}</span>
      </div>
    </div>

    <div class="dialog-footer">
      <Button variant="secondary" :disabled="updateStore.busy" @click="onLater">
        {{ t('header.updateLater') }}
      </Button>
      <Button
        variant="primary"
        :disabled="updateStore.busy"
        @click="onPrimary"
      >
        {{ primaryLabel }}
      </Button>
    </div>
  </div>
</template>

<script setup lang="ts">
import { computed, onMounted, ref } from 'vue'
import { Download, RefreshCw, X } from 'lucide-vue-next'
import { getVersion } from '@tauri-apps/api/app'
import Button from '@/components/ui/Button.vue'
import { useUpdaterStore } from '@/stores/updater'
import { t } from '@/i18n'

const emit = defineEmits<{ close: [] }>()

const updateStore = useUpdaterStore()

const currentVersion = ref('')

const currentVersionLabel = computed(() => (currentVersion.value ? `v${currentVersion.value}` : '—'))
const nextVersionLabel = computed(() =>
  updateStore.availableVersion ? `v${updateStore.availableVersion}` : '—',
)

/** 主按钮文案：deb 下载安装包，auto 直接更新；下载/安装中禁用 */
const primaryLabel = computed(() => {
  if (updateStore.status === 'downloading') return t('store.downloading')
  if (updateStore.status === 'installing') return t('store.installing')
  return updateStore.installKind === 'deb'
    ? t('header.updateDownloadPackage')
    : t('header.updateInstallNow')
})

function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`
  return `${(bytes / 1024 / 1024).toFixed(1)} MB`
}

function onLater() {
  updateStore.dismissUpdateBanner()
  emit('close')
}

async function onPrimary() {
  if (updateStore.busy) return
  const ok = await updateStore.downloadAndInstall()
  // deb：包已落盘提示手动安装（store 内有 toast），弹窗使命完成
  // auto：downloadAndInstall 成功后会 relaunch，走到这里即失败（toast 已在 store 内弹出）
  if (ok && updateStore.installKind === 'deb') emit('close')
}

onMounted(async () => {
  // 浏览器预览下没有 Tauri 环境，读取失败时保留占位符
  if (!('__TAURI_INTERNALS__' in window)) return
  try {
    currentVersion.value = await getVersion()
  } catch {
    currentVersion.value = ''
  }
})
</script>

<style scoped>
.update-dialog {
  display: flex;
  flex-direction: column;
  /* 宽度交给外层 .modal-content 控制（max-width 560px），内容始终撑满不留白 */
  width: 100%;
}

.dialog-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: var(--space-4) var(--space-5);
  border-bottom: 1px solid var(--border-default);
}

.header-title {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  min-width: 0;
}

.title-icon {
  color: var(--brand-500);
  flex-shrink: 0;
}

.header-title h2 {
  margin: 0;
  font-size: var(--text-base);
  font-weight: var(--font-semibold);
  color: var(--text-primary);
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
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
  transition: var(--transition-colors);
}

.icon-btn:hover:not(:disabled) {
  background: var(--surface-hover);
  color: var(--text-primary);
}

.icon-btn:disabled {
  opacity: 0.5;
  cursor: not-allowed;
}

.dialog-body {
  display: flex;
  flex-direction: column;
  gap: var(--space-3);
  padding: var(--space-4) var(--space-5);
}

.notes-title {
  font-size: var(--text-sm);
  font-weight: var(--font-semibold);
  color: var(--text-primary);
}

/* 更新说明滚动区：高度受限，长 release body 不撑爆弹窗 */
.release-notes {
  max-height: 260px;
  overflow-y: auto;
  padding: var(--space-3);
  border: 1px solid var(--border-default);
  border-radius: var(--radius-md);
  background: var(--surface-default, transparent);
  font-size: var(--text-sm);
  line-height: 1.6;
  color: var(--text-secondary);
  white-space: pre-wrap;
  word-break: break-word;
}

.progress-area {
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
}

.progress-bar {
  height: 6px;
  border-radius: 3px;
  background: var(--surface-hover);
  overflow: hidden;
}

.progress-fill {
  height: 100%;
  border-radius: 3px;
  background: var(--brand-500);
  transition: width 0.2s ease;
}

.progress-text {
  font-size: var(--text-xs);
  color: var(--text-secondary);
  text-align: right;
}

.installing-row {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  font-size: var(--text-sm);
  color: var(--text-secondary);
}

.spinning {
  animation: update-spin 1s linear infinite;
  color: var(--brand-500);
}

@keyframes update-spin {
  from {
    transform: rotate(0deg);
  }
  to {
    transform: rotate(360deg);
  }
}

.dialog-footer {
  display: flex;
  justify-content: flex-end;
  gap: var(--space-2);
  padding: var(--space-3) var(--space-5);
  border-top: 1px solid var(--border-default);
}
</style>
