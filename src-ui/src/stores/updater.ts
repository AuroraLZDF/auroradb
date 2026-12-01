import { ref, computed } from 'vue'
import { defineStore } from 'pinia'
import { check, type Update } from '@tauri-apps/plugin-updater'
import { relaunch } from '@tauri-apps/plugin-process'
import { invoke } from '@tauri-apps/api/core'
import { listen } from '@tauri-apps/api/event'
import { globalToast } from '@/composables/useToast'
import { t } from '@/i18n'

/** 检查更新流程的状态，用于驱动顶部入口按钮的文案与禁用态 */
type UpdaterStatus = 'idle' | 'checking' | 'downloading' | 'installing'

/**
 * 安装形态：`auto` 由内置更新器原地替换（AppImage 及非 Linux 平台），
 * `deb` 下载安装包后通过 pkexec + apt-get 应用内安装，失败回退系统包安装器。
 */
type InstallKind = 'auto' | 'deb'

/** 更新包下载进度事件，由 Rust 侧 download_update_package 发送 */
interface PackageProgress {
  downloaded: number
  total: number | null
}

const PROGRESS_EVENT = 'updater://package-progress'

function isTauri(): boolean {
  return '__TAURI_INTERNALS__' in window
}

/** 发行版页面：检查更新失败时给用户一个可自助的出口 */
const RELEASES_URL = 'https://github.com/AuroraLZDF/auroradb/releases/latest'

/** 更新源偶发 5xx / 连接被重置：重试比直接把英文错误抛给用户更有用 */
const CHECK_ATTEMPTS = 3
const CHECK_RETRY_DELAY_MS = 800

function wait(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms))
}

/**
 * 带重试的更新检查。
 *
 * Tauri 的 updater 只要某个更新源返回非 2xx（GitHub 偶发 504、限流）就整体失败，
 * 单次抖动不该让用户看到报错，所以这里对可重试的失败退避重试。
 */
async function checkWithRetry(): Promise<Update | null> {
  let lastError: unknown = null
  for (let attempt = 1; attempt <= CHECK_ATTEMPTS; attempt += 1) {
    try {
      return await check()
    } catch (error) {
      lastError = error
      if (attempt < CHECK_ATTEMPTS) await wait(CHECK_RETRY_DELAY_MS * attempt)
    }
  }
  throw lastError
}

/** 把 updater 的英文错误翻译成用户能自己动手的提示 */
function describeCheckFailure(message: string): string {
  // 「Could not fetch a valid release JSON」= 更新源返回了非 2xx（GitHub 504、被拦截等）
  if (message.includes('Could not fetch a valid release JSON')) {
    return t('store.checkFailedNetwork', { url: RELEASES_URL })
  }
  // 清单里没有当前平台的条目（例如只发布了 Linux 包）
  if (message.includes('was not found in the response') || message.includes('Could not find a release')) {
    return t('store.checkFailedPlatform', { url: RELEASES_URL })
  }
  return t('store.checkFailed', { message })
}

/** deb 安装包信息：地址与期望的 SHA-256（由 tools/publish/linux.sh 写入顶层 deb 字段） */
interface DebPackage {
  url: string
  /** 清单未提供时为 undefined，下载命令会告警但不阻断（兼容旧清单） */
  sha256?: string
}

/** 从更新清单里取 deb 安装包地址与校验值 */
function debPackage(raw: Record<string, unknown>): DebPackage {
  const deb = raw.deb as { url?: unknown; sha256?: unknown } | undefined
  const sha256 = typeof deb?.sha256 === 'string' ? deb.sha256.trim() : ''
  return {
    url: typeof deb?.url === 'string' ? deb.url : '',
    sha256: sha256 || undefined,
  }
}

/** 从下载地址里取文件名，兼作落盘名 */
function packageFileName(url: string): string {
  const base = url.replace(/[`\s]/g, '').split('/').pop() ?? ''
  try {
    return decodeURIComponent(base) || 'auroradb-update.deb'
  } catch {
    return base || 'auroradb-update.deb'
  }
}

export const useUpdaterStore = defineStore('updater', () => {
  const status = ref<UpdaterStatus>('idle')
  /** 待安装的新版本号，空串表示当前没有已发现的更新 */
  const availableVersion = ref('')
  /** 已下载字节数与总字节数（总大小未知时为 null） */
  const downloaded = ref(0)
  const totalBytes = ref<number | null>(null)
  /** 当前安装形态，决定「下载并安装」走内置更新器还是手动安装包 */
  const installKind = ref<InstallKind>('auto')
  /** deb 更新包地址，仅 installKind 为 deb 时使用 */
  const packageUrl = ref('')
  /** deb 更新包期望的 SHA-256（清单未提供时为空串，下载时不校验） */
  const packageSha256 = ref('')
  /** 当前更新版本的说明（latest.json 顶层 notes，通常为 release body） */
  const releaseNotes = ref('')
  /** 更新弹窗显隐：横幅「立即更新」与工具栏菜单入口共享 */
  const showUpdateDialog = ref(false)
  /** 用户点「稍后」记录的版本号：同版本本次会话不再弹横幅，发现新版本号时重新提醒 */
  const dismissedVersion = ref('')

  const busy = computed(() => status.value !== 'idle')

  const progress = computed(() => {
    if (status.value !== 'downloading' || !totalBytes.value) return null
    return Math.min(100, Math.round((downloaded.value / totalBytes.value) * 100))
  })

  /** 供按钮展示的文案 */
  const label = computed(() => {
    switch (status.value) {
      case 'checking':
        return t('store.checkingUpdate')
      case 'downloading':
        return progress.value === null
          ? t('store.downloading')
          : t('store.downloadingProgress', { progress: progress.value })
      case 'installing':
        return t('store.installing')
      default:
        return t('store.checkUpdate')
    }
  })

  let pending: Update | null = null

  /**
   * 检查是否有新版本；有更新时返回版本号，否则返回 null。
   *
   * `silent` 用于启动后的自动检查：所有结果都不弹 toast，
   * 发现新版本时仅驱动横幅/弹窗状态，不打扰用户。
   */
  async function checkForUpdate(options?: { silent?: boolean }): Promise<string | null> {
    const silent = options?.silent === true
    if (!isTauri()) {
      if (!silent) globalToast.warning(t('store.desktopOnly'))
      return null
    }
    if (busy.value) return null

    status.value = 'checking'
    try {
      installKind.value = (await invoke<string>('get_update_install_kind')) === 'deb' ? 'deb' : 'auto'
      const update = await checkWithRetry()
      if (!update) {
        if (!silent) globalToast.success(t('store.upToDate'))
        return null
      }
      // 重复检查时释放上一次的远端资源，避免句柄泄漏
      if (pending) await pending.close()
      pending = update
      if (availableVersion.value !== update.version) dismissedVersion.value = ''
      availableVersion.value = update.version
      releaseNotes.value = typeof update.body === 'string' ? update.body : ''
      packageUrl.value = ''
      packageSha256.value = ''

      if (installKind.value === 'deb') {
        const pkg = debPackage(update.rawJson)
        // deb 走手动安装，不保留内置更新器的资源
        await update.close()
        pending = null
        if (!pkg.url) {
          availableVersion.value = ''
          if (!silent) globalToast.warning(t('store.debPackageMissing'))
          return null
        }
        packageUrl.value = pkg.url
        packageSha256.value = pkg.sha256 ?? ''
      }

      if (!silent) globalToast.info(t('store.updateAvailable', { version: update.version }))
      return update.version
    } catch (error) {
      if (silent) return null
      const message = error instanceof Error ? error.message : String(error)
      globalToast.error(describeCheckFailure(message))
      return null
    } finally {
      status.value = 'idle'
    }
  }

  /** 启动静默检查：成功/失败/已是最新都不打扰，发现新版本仅驱动横幅与弹窗 */
  async function autoCheckForUpdate(): Promise<void> {
    await checkForUpdate({ silent: true })
  }

  /** 「稍后」：本次会话不再为当前已发现的版本弹横幅 */
  function dismissUpdateBanner(): void {
    dismissedVersion.value = availableVersion.value
  }

  /** 下载并安装已发现的更新；安装完成后调用方应提示重启 */
  async function downloadAndInstall(): Promise<boolean> {
    if (installKind.value === 'deb') return downloadPackage()

    if (!pending) {
      globalToast.warning(t('store.checkFirst'))
      return false
    }

    downloaded.value = 0
    totalBytes.value = null
    status.value = 'downloading'
    try {
      await pending.downloadAndInstall((event) => {
        switch (event.event) {
          case 'Started':
            totalBytes.value = event.data.contentLength ?? null
            break
          case 'Progress':
            downloaded.value += event.data.chunkLength
            break
          case 'Finished':
            status.value = 'installing'
            break
        }
      })
      // 安装完成后必须重启，新版本才会生效
      globalToast.success(t('store.updateInstalled'))
      await relaunch()
      return true
    } catch (error) {
      status.value = 'idle'
      globalToast.error(
        t('store.updateFailed', {
          message: error instanceof Error ? error.message : String(error),
        }),
      )
      return false
    }
  }

  /** deb 安装：下载到下载目录 → pkexec 应用内安装 → 自动重启；失败回退唤起系统包安装器 */
  async function downloadPackage(): Promise<boolean> {
    if (!packageUrl.value) {
      globalToast.warning(t('store.checkFirst'))
      return false
    }

    downloaded.value = 0
    totalBytes.value = null
    status.value = 'downloading'
    const unlisten = await listen<PackageProgress>(PROGRESS_EVENT, ({ payload }) => {
      downloaded.value = payload.downloaded
      totalBytes.value = payload.total
    })
    let path = ''
    try {
      path = await invoke<string>('download_update_package', {
        url: packageUrl.value,
        fileName: packageFileName(packageUrl.value),
        // 清单未提供校验值时不传，Rust 侧会记录告警但不阻断
        sha256: packageSha256.value || undefined,
      })
    } catch (error) {
      globalToast.error(
        t('store.updateFailed', {
          message: error instanceof Error ? error.message : String(error),
        }),
      )
      return false
    } finally {
      unlisten()
    }

    // 无论安装成败，这次下载都已消费，清空待更新状态
    availableVersion.value = ''
    packageUrl.value = ''
    packageSha256.value = ''

    // 应用内安装：pkexec 弹系统授权框，apt-get 解析依赖并静默升级
    status.value = 'installing'
    try {
      await invoke('install_deb_package', { path })
    } catch (error) {
      status.value = 'idle'
      // 回退：打开安装包文件本身（Linux 上 xdg-open 会直接唤起包安装器）
      invoke('reveal_update_package', { path }).catch(() => {})
      globalToast.warning(
        t('store.debInstallFallback', {
          message: error instanceof Error ? error.message : String(error),
        }),
      )
      return false
    }
    // 升级已替换二进制，relaunch 从同路径启动即新版本
    globalToast.success(t('store.updateInstalled'))
    await relaunch().catch(() => {})
    status.value = 'idle'
    return true
  }

  return {
    status,
    busy,
    progress,
    label,
    availableVersion,
    releaseNotes,
    showUpdateDialog,
    dismissedVersion,
    installKind,
    downloaded,
    totalBytes,
    checkForUpdate,
    autoCheckForUpdate,
    dismissUpdateBanner,
    downloadAndInstall,
  }
})
