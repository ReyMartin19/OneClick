<script setup lang="ts">
import { ref, computed, onMounted, onUnmounted, nextTick } from 'vue'
import { invoke } from '@tauri-apps/api/core'
import { open } from '@tauri-apps/plugin-dialog'

type LaunchEntry =
  | { type: 'app'; path: string }
  | { type: 'file'; path: string; opener: string | null }

// Entries only carry an id while they are in memory. `toDiskEntry` removes it
// before anything is serialized.
type EntryWithId = LaunchEntry & { id: string }

interface GroupEntry {
  name: string
  apps: EntryWithId[]
}

interface AppEntry {
  name: string
  path: string
}

interface LoadGroupsResult {
  status: 'ok' | 'missing' | 'error'
  data: unknown
  message: string | null
  backup_available: boolean
  legacy: boolean
}

interface ShortcutOutcome {
  changed: boolean
  foreign: boolean
  message: string
}

type NormalizeResult =
  | { ok: true; groups: GroupEntry[]; changed: boolean }
  | { ok: false; message: string }

let entryIdCounter = 0

function nextEntryId(): string {
  entryIdCounter += 1
  return `entry-${entryIdCounter}`
}

function withId(entry: LaunchEntry): EntryWithId {
  return { ...entry, id: nextEntryId() }
}

function toDiskEntry(entry: EntryWithId): LaunchEntry {
  return entry.type === 'app'
    ? { type: 'app', path: entry.path }
    : { type: 'file', path: entry.path, opener: entry.opener }
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function normalizeEntry(
  raw: unknown,
  groupLabel: string,
  index: number,
): { entry: LaunchEntry; changed: boolean } | { error: string } {
  const where = `${groupLabel}, entry ${index + 1}`

  if (typeof raw === 'string') {
    if (raw.length === 0) return { error: `${where}: path must be a non-empty string` }
    return { entry: { type: 'app', path: raw }, changed: true }
  }

  if (!isRecord(raw)) {
    return { error: `${where}: expected a path string or an entry object` }
  }

  if (!('type' in raw)) {
    // Legacy object form: treated as a file entry and written back with a type.
    if (typeof raw.path !== 'string' || raw.path.length === 0) {
      return { error: `${where}: path must be a non-empty string` }
    }
    if (raw.opener !== undefined && raw.opener !== null && typeof raw.opener !== 'string') {
      return { error: `${where}: opener must be a string or null` }
    }
    return {
      entry: { type: 'file', path: raw.path, opener: raw.opener ?? null },
      changed: true,
    }
  }

  if (typeof raw.path !== 'string' || raw.path.length === 0) {
    return { error: `${where}: path must be a non-empty string` }
  }

  if (raw.type === 'app') {
    const changed = Object.keys(raw).some(key => key !== 'type' && key !== 'path')
    return { entry: { type: 'app', path: raw.path }, changed }
  }

  if (raw.type === 'file') {
    if (raw.opener !== undefined && raw.opener !== null && typeof raw.opener !== 'string') {
      return { error: `${where}: opener must be a string or null` }
    }
    const changed =
      raw.opener === undefined ||
      Object.keys(raw).some(key => key !== 'type' && key !== 'path' && key !== 'opener')
    return {
      entry: { type: 'file', path: raw.path, opener: raw.opener ?? null },
      changed,
    }
  }

  return { error: `${where}: unknown entry type "${String(raw.type)}"` }
}

function collectRawGroups(
  data: unknown,
): { ok: true; groups: unknown[]; changed: boolean } | { ok: false; message: string } {
  if (Array.isArray(data)) return { ok: true, groups: data, changed: false }

  if (!isRecord(data)) {
    return { ok: false, message: 'Invalid groups data: expected an array or object' }
  }

  if ('groups' in data) {
    if (!Array.isArray(data.groups)) {
      return { ok: false, message: 'Invalid groups data: "groups" must be an array' }
    }
    return { ok: true, groups: data.groups, changed: false }
  }

  if ('version' in data) {
    return { ok: false, message: 'Invalid groups data: "groups" must be an array' }
  }

  // Legacy `{ name: entries[] }` object map.
  return {
    ok: true,
    groups: Object.entries(data).map(([name, apps]) => ({ name, apps })),
    changed: true,
  }
}

function normalizeGroups(data: unknown): NormalizeResult {
  const collected = collectRawGroups(data)
  if (!collected.ok) return collected

  let changed = collected.changed
  const groups: GroupEntry[] = []

  for (let groupIndex = 0; groupIndex < collected.groups.length; groupIndex += 1) {
    const rawGroup = collected.groups[groupIndex]
    if (!isRecord(rawGroup)) {
      return { ok: false, message: `Group ${groupIndex + 1}: expected an object` }
    }
    if (typeof rawGroup.name !== 'string') {
      return { ok: false, message: `Group ${groupIndex + 1}: name must be a string` }
    }

    const groupLabel = `Group "${rawGroup.name}"`
    if (!Array.isArray(rawGroup.apps)) {
      return {
        ok: false,
        message: `${groupLabel} (group ${groupIndex + 1}): apps must be an array`,
      }
    }
    if (Object.keys(rawGroup).some(key => key !== 'name' && key !== 'apps')) {
      changed = true
    }

    const apps: EntryWithId[] = []
    for (let entryIndex = 0; entryIndex < rawGroup.apps.length; entryIndex += 1) {
      const result = normalizeEntry(rawGroup.apps[entryIndex], groupLabel, entryIndex)
      if ('error' in result) {
        return { ok: false, message: result.error }
      }
      if (result.changed) changed = true
      apps.push(withId(result.entry))
    }

    groups.push({ name: rawGroup.name, apps })
  }

  return { ok: true, groups, changed }
}

function entriesMatch(a: LaunchEntry, b: LaunchEntry): boolean {
  if (a.type !== b.type) return false
  if (a.path.toLowerCase() !== b.path.toLowerCase()) return false
  const aOpener = a.type === 'file' ? a.opener : null
  const bOpener = b.type === 'file' ? b.opener : null
  return aOpener === bOpener
}

const groups = ref<GroupEntry[]>([])
const selectedGroup = ref<string | null>(null)
const groupNameInput = ref('')
const appPathInput = ref('')
const openerInput = ref('')
const selectedEntryId = ref<string | null>(null)
const statusMsg = ref('')
const statusType = ref<'success' | 'error' | 'warning' | ''>('')
const creatingShortcut = ref(false)
const installedApps = ref<AppEntry[]>([])
const showAppPicker = ref(false)
const appSearchQuery = ref('')
const loadingApps = ref(false)
const openMenu = ref<string | null>(null)
const renaming = ref<string | null>(null)
const renameInput = ref('')
const dragIndex = ref<number | null>(null)
const dragOverIndex = ref<number | null>(null)
const entryType = ref<'app' | 'file'>('app')
const loadError = ref<string | null>(null)
const savingDisabled = ref(false)
const backupAvailable = ref(false)
let statusTimer: ReturnType<typeof setTimeout> | null = null


const groupNames = computed(() => groups.value.map(g => g.name))

function getGroup(name: string) {
  return groups.value.find(g => g.name === name)
}

function groupNameError(name: string): string | null {
  if (!name.trim()) return 'Enter a group name'
  if (name !== name.trim()) return 'Group name cannot start or end with a space'
  if ([...name].length > 64) return 'Group name must be 64 characters or fewer'
  if (/[\u0000-\u001f<>:"/\\|?*]/.test(name)) return 'Group name contains invalid characters'
  if (name.endsWith('.')) return 'Group name cannot end with a dot'
  const stem = name.split('.')[0].toUpperCase()
  if (['CON', 'PRN', 'AUX', 'NUL'].includes(stem) || /^(COM|LPT)[1-9]$/.test(stem)) {
    return 'That name is reserved by Windows'
  }
  return null
}

function groupNameTaken(name: string, except?: string) {
  const lower = name.toLowerCase()
  return groups.value.some(g => g.name !== except && g.name.toLowerCase() === lower)
}

function groupApps(name: string) {
  return getGroup(name)?.apps ?? []
}

const currentApps = computed(() =>
  selectedGroup.value ? groupApps(selectedGroup.value) : []
)

const filteredApps = computed(() => {
  const q = appSearchQuery.value.toLowerCase()
  return q
    ? installedApps.value.filter(a => a.name.toLowerCase().includes(q) || a.path.toLowerCase().includes(q))
    : installedApps.value
})

async function loadGroups() {
  try {
    const result = await invoke<LoadGroupsResult>('load_groups')
    backupAvailable.value = result.backup_available

    if (result.status === 'error') {
      groups.value = []
      selectedGroup.value = null
      selectedEntryId.value = null
      savingDisabled.value = true
      loadError.value = result.message ?? 'Could not load groups.json'
      return
    }

    if (result.status === 'missing') {
      groups.value = []
      selectedGroup.value = null
      selectedEntryId.value = null
      savingDisabled.value = false
      loadError.value = null
      return
    }

    const normalized = normalizeGroups(result.data)
    if (!normalized.ok) {
      groups.value = []
      selectedGroup.value = null
      selectedEntryId.value = null
      savingDisabled.value = true
      loadError.value = normalized.message
      return
    }

    loadError.value = null
    savingDisabled.value = false
    groups.value = normalized.groups
    selectedEntryId.value = null
    selectedGroup.value = groupNames.value[0] ?? null

    // The Rust side normalizes the file wrapper but not individual entries, so
    // write back once when migration changed any entry (or a legacy shape was
    // used). A clean file is never rewritten on load.
    if (normalized.changed || result.legacy) {
      await saveGroups()
    }
  } catch (e) {
    groups.value = []
    selectedGroup.value = null
    selectedEntryId.value = null
    savingDisabled.value = true
    loadError.value = String(e)
  }
}

async function saveGroups() {
  if (savingDisabled.value) return
  try {
    await invoke('save_groups', {
      data: JSON.stringify({
        version: 1,
        groups: groups.value.map(group => ({
          name: group.name,
          apps: group.apps.map(toDiskEntry),
        })),
      }),
    })
  } catch {
    showStatus('Failed to save groups', 'error')
  }
}

async function retryLoad() {
  await loadGroups()
}

async function restoreFromBackup() {
  try {
    const data = await invoke<unknown>('restore_groups')
    const normalized = normalizeGroups(data)
    if (!normalized.ok) {
      showStatus(`Restore failed: ${normalized.message}`, 'error')
      return
    }
    groups.value = normalized.groups
    selectedGroup.value = groupNames.value[0] ?? null
    selectedEntryId.value = null
    loadError.value = null
    savingDisabled.value = false
    if (normalized.changed) {
      await saveGroups()
    }
    showStatus('Restored from backup', 'success')
  } catch (e) {
    showStatus(`Restore failed: ${e}`, 'error')
  }
}

async function startFresh() {
  try {
    await invoke('start_fresh')
    groups.value = []
    selectedGroup.value = null
    selectedEntryId.value = null
    loadError.value = null
    savingDisabled.value = false
    backupAvailable.value = false
    showStatus('Started fresh', 'success')
  } catch (e) {
    showStatus(`Could not start fresh: ${e}`, 'error')
  }
}

function addGroup() {
  const raw = groupNameInput.value
  const error = groupNameError(raw)
  if (error) return showStatus(error, 'error')

  const name = raw.trim()
  if (groupNameTaken(name)) {
    return showStatus('Group names must be unique (case-insensitive)', 'error')
  }

  groups.value.push({ name, apps: [] })
  selectedGroup.value = name
  groupNameInput.value = ''
  saveGroups()
  showStatus(`Group "${name}" created`, 'success')
}

async function deleteGroup(name: string) {
  const idx = groups.value.findIndex(g => g.name === name)
  if (idx === -1) return
  if (renaming.value === name) renaming.value = null
  groups.value.splice(idx, 1)
  if (selectedGroup.value === name) {
    selectedGroup.value = groupNames.value[0] ?? null
    selectedEntryId.value = null
  }
  openMenu.value = null
  saveGroups()
  await syncDeletedShortcut(name)
}

async function syncDeletedShortcut(name: string) {
  try {
    const outcome = await invoke<ShortcutOutcome>('delete_shortcut', { name })
    if (outcome.changed) {
      showStatus(`Deleted "${name}"; shortcut removed`, 'success')
    } else if (outcome.foreign) {
      showStatus(`Deleted "${name}". ${outcome.message}`, 'warning')
    } else {
      showStatus(`Deleted "${name}"`, 'success')
    }
  } catch {
    showStatus(`Deleted "${name}", but its shortcut could not be removed`, 'warning')
  }
}

function selectGroup(name: string) {
  selectedGroup.value = name
  selectedEntryId.value = null
  openMenu.value = null
}

function onGroupClick(name: string) {
  if (renaming.value !== null && renaming.value !== name) {
    cancelRename()
  }
  if (renaming.value !== name) selectGroup(name)
}

function toggleMenu(name: string) {
  openMenu.value = openMenu.value === name ? null : name
}

function startRename(name: string) {
  renaming.value = name
  renameInput.value = name
  openMenu.value = null
  nextTick(() => {
    const el = document.querySelector('.rename-input') as HTMLInputElement
    el?.focus()
    el?.select()
  })
}

async function confirmRename(oldName: string) {
  const raw = renameInput.value
  if (!raw.trim()) {
    renaming.value = null
    return showStatus('Enter a group name', 'error')
  }
  const error = groupNameError(raw)
  if (error) return showStatus(error, 'error')

  const newName = raw.trim()
  if (newName === oldName) {
    renaming.value = null
    return
  }
  if (groupNameTaken(newName, oldName)) {
    return showStatus('Group names must be unique (case-insensitive)', 'error')
  }
  const entry = getGroup(oldName)
  if (!entry) {
    renaming.value = null
    return
  }
  entry.name = newName
  if (selectedGroup.value === oldName) selectedGroup.value = newName
  renaming.value = null
  saveGroups()
  await syncRenamedShortcut(oldName, newName)
}

async function syncRenamedShortcut(oldName: string, newName: string) {
  try {
    const outcome = await invoke<ShortcutOutcome>('rename_shortcut', {
      oldName,
      newName,
    })
    if (outcome.changed) {
      showStatus(`Renamed to "${newName}"; shortcut updated`, 'success')
    } else if (outcome.foreign) {
      showStatus(`Renamed to "${newName}". ${outcome.message}`, 'warning')
    } else {
      showStatus(`Renamed to "${newName}"`, 'success')
    }
  } catch {
    showStatus(`Renamed to "${newName}", but its shortcut could not be updated`, 'warning')
  }
}

function cancelRename() {
  renaming.value = null
}

// ── Drag & drop reorder ──────────────────────────────────────────────────

function onDragStart(index: number, e: DragEvent) {
  dragIndex.value = index
  if (e.dataTransfer) {
    e.dataTransfer.effectAllowed = 'move'
    e.dataTransfer.setData('text/plain', String(index))
  }
  document.body.classList.add('dragging')
}

function onDragEnter(index: number, e: DragEvent) {
  e.preventDefault()
  if (e.dataTransfer) e.dataTransfer.dropEffect = 'move'
  if (dragIndex.value !== null) {
    dragOverIndex.value = index
  }
}

function onDragOver(index: number, e: DragEvent) {
  e.preventDefault()
  if (e.dataTransfer) e.dataTransfer.dropEffect = 'move'
  if (dragIndex.value !== null && dragIndex.value !== index) {
    dragOverIndex.value = index
  }
}

function onDragLeave(e: DragEvent) {
  if (e.currentTarget && e.relatedTarget && (e.currentTarget as Node).contains(e.relatedTarget as Node)) {
    return
  }
  dragOverIndex.value = null
}

function onDrop(index: number) {
  if (dragIndex.value === null || dragIndex.value === index) return
  const item = groups.value.splice(dragIndex.value, 1)[0]
  groups.value.splice(index, 0, item)
  dragIndex.value = null
  dragOverIndex.value = null
  saveGroups()
}

function onDragEnd() {
  dragIndex.value = null
  dragOverIndex.value = null
  document.body.classList.remove('dragging')
}

// ── App / File management ────────────────────────────────────────────────

async function browseForApp() {
  try {
    const filter = entryType.value === 'app'
      ? [{ name: 'Executable', extensions: ['exe'] }]
      : [{ name: 'All files', extensions: ['*'] }]
    const result = await open({ filters: filter, multiple: false })
    if (result) appPathInput.value = result as string
  } catch {
    showStatus('Could not open file browser', 'error')
  }
}

async function browseForOpener() {
  try {
    const result = await open({
      filters: [{ name: 'Executable', extensions: ['exe'] }],
      multiple: false,
    })
    if (result) openerInput.value = result as string
  } catch {
    showStatus('Could not open file browser', 'error')
  }
}

function setEntryType(type: 'app' | 'file') {
  if (entryType.value === type) return
  entryType.value = type
  appPathInput.value = ''
  openerInput.value = ''
  showAppPicker.value = false
}

async function addApp() {
  const path = appPathInput.value.trim()
  if (!path) return showStatus('Enter or browse a path', 'error')
  if (!selectedGroup.value) return showStatus('Select a group first', 'error')
  const entry = getGroup(selectedGroup.value)
  if (!entry) return showStatus('Select a group first', 'error')

  let newEntry: LaunchEntry
  let fileMissing = false

  if (entryType.value === 'app') {
    newEntry = { type: 'app', path }
  } else {
    const opener = openerInput.value.trim() || null
    if (opener) {
      if (!opener.toLowerCase().endsWith('.exe')) {
        return showStatus('Opener must be an .exe file', 'error')
      }
      let openerExists = false
      try {
        openerExists = await invoke<boolean>('path_exists', { path: opener })
      } catch {
        return showStatus('Could not check opener path', 'error')
      }
      if (!openerExists) return showStatus('Opener not found', 'error')
    }
    try {
      fileMissing = !(await invoke<boolean>('path_exists', { path }))
    } catch {
      fileMissing = false
    }
    newEntry = { type: 'file', path, opener }
  }

  if (entry.apps.some(existing => entriesMatch(existing, newEntry))) {
    return showStatus('That entry is already in this group', 'error')
  }

  entry.apps.push(withId(newEntry))
  saveGroups()
  if (fileMissing) {
    showStatus('Added, but the file was not found', 'warning')
  } else {
    showStatus(entryType.value === 'app' ? 'App added' : 'File added', 'success')
  }
  appPathInput.value = ''
  openerInput.value = ''
}

function removeApp() {
  if (!selectedGroup.value || selectedEntryId.value === null) return
  const entry = getGroup(selectedGroup.value)
  if (entry) {
    entry.apps = entry.apps.filter(a => a.id !== selectedEntryId.value)
  }
  selectedEntryId.value = null
  saveGroups()
  showStatus('Removed', 'success')
}

async function launchGroup() {
  if (!selectedGroup.value) return
  const apps = groupApps(selectedGroup.value)
  if (apps.length === 0) return showStatus('No entries in this group', 'error')
  try {
    await invoke('launch_apps', { entries: apps.map(toDiskEntry) })
    showStatus(`Launched ${apps.length} item${apps.length > 1 ? 's' : ''}`, 'success')
  } catch (e) {
    showStatus(String(e), 'error')
  }
}

async function createShortcut() {
  if (!selectedGroup.value) return showStatus('Select a group first', 'error')
  if (creatingShortcut.value) return

  creatingShortcut.value = true
  try {
    await invoke('create_shortcut', { groupName: selectedGroup.value })
    showStatus(`Shortcut created for "${selectedGroup.value}"`, 'success')
  } catch (e) {
    showStatus(String(e), 'error')
  } finally {
    creatingShortcut.value = false
  }
}

async function loadInstalledApps() {
  if (installedApps.value.length > 0) return
  loadingApps.value = true
  try {
    installedApps.value = await invoke<AppEntry[]>('list_installed_apps')
  } catch {
    installedApps.value = []
  } finally {
    loadingApps.value = false
  }
}

function toggleAppPicker() {
  showAppPicker.value = !showAppPicker.value
  if (showAppPicker.value) {
    appSearchQuery.value = ''
    loadInstalledApps()
  }
}

function pickApp(app: AppEntry) {
  appPathInput.value = app.path
  entryType.value = 'app'
  showAppPicker.value = false
}

function onDocumentClick(e: MouseEvent) {
  const el = e.target as HTMLElement
  if (!el.closest('.app-picker-panel') && !el.closest('.btn-group')) {
    showAppPicker.value = false
  }
  if (!el.closest('.group-menu') && !el.closest('.group-menu-btn')) {
    openMenu.value = null
  }
  if (renaming.value && !el.closest('.group-item')) {
    confirmRename(renaming.value)
  }
}

onMounted(() => {
  loadGroups()
  document.addEventListener('click', onDocumentClick)
})

onUnmounted(() => {
  document.removeEventListener('click', onDocumentClick)
  if (statusTimer !== null) {
    clearTimeout(statusTimer)
    statusTimer = null
  }
})

function appName(path: string) {
  return path.split(/[\\/]/).pop()?.replace('.exe', '') ?? path
}

function appDir(path: string) {
  const parts = path.split(/[\\/]/)
  parts.pop()
  return parts.join('\\')
}

function openerName(path: string) {
  return path.split(/[\\/]/).pop()?.replace(/\.exe$/i, '') ?? path
}

function openerLabel(entry: LaunchEntry): string {
  if (entry.type === 'app') return ''
  return entry.opener ? `Opens with ${openerName(entry.opener)}` : 'Opens with default app'
}

function entrySubtitle(entry: LaunchEntry): string {
  if (entry.type === 'app') return appDir(entry.path)
  return openerLabel(entry)
}

function entryBadge(entry: LaunchEntry): string {
  if (entry.type === 'app') return appName(entry.path).charAt(0).toUpperCase()
  return 'F'
}

function showStatus(msg: string, type: 'success' | 'error' | 'warning') {
  if (statusTimer !== null) {
    clearTimeout(statusTimer)
  }
  statusMsg.value = msg
  statusType.value = type
  statusTimer = setTimeout(() => {
    statusMsg.value = ''
    statusType.value = ''
    statusTimer = null
  }, 2500)
}
</script>

<template>
  <div class="shell">

    <aside class="sidebar">
      <div class="sidebar-top">
        <p class="sidebar-label">GROUPS</p>

        <div class="group-list">
          <div
            v-for="(name, idx) in groupNames"
            :key="name"
            class="group-item"
            :class="{
              active: selectedGroup === name,
              'drag-over': dragOverIndex === idx && dragIndex !== idx,
              dragging: dragIndex === idx
            }"
            :draggable="renaming !== name"
            @click="onGroupClick(name)"
            @dragstart="onDragStart(idx, $event)"
            @dragenter="onDragEnter(idx, $event)"
            @dragover="onDragOver(idx, $event)"
            @dragleave="onDragLeave"
            @drop="onDrop(idx)"
            @dragend="onDragEnd"
          >
            <span class="group-dot" />
            <template v-if="renaming === name">
              <input
                v-model="renameInput"
                class="rename-input"
                @click.stop
                @keyup.enter="confirmRename(name)"
                @keyup.escape="cancelRename"
              />
            </template>
            <span v-else class="group-name">{{ name }}</span>
            <span class="group-badge">{{ groupApps(name).length }}</span>
            <button class="group-menu-btn" @click.stop="toggleMenu(name)">⋮</button>
            <div v-if="openMenu === name" class="group-menu" @click.stop>
              <button class="menu-item" @click="startRename(name)">Rename</button>
              <button class="menu-item menu-danger" @click="deleteGroup(name)">Delete</button>
            </div>
          </div>

          <div v-if="groupNames.length === 0" class="empty-groups">
            No groups yet
          </div>
        </div>
      </div>

      <div class="sidebar-bottom">
        <div class="divider" />
        <input
          v-model="groupNameInput"
          class="input"
          placeholder="New group name…"
          @keyup.enter="addGroup"
        />
        <div class="sidebar-actions">
          <button class="btn btn-muted" @click="addGroup">+ Add</button>
        </div>
      </div>
    </aside>

    <div class="vdivider" />

    <main class="main">

      <div class="main-header">
        <h2 class="main-title">{{ selectedGroup ?? 'Select a group' }}</h2>
        <span v-if="statusMsg" class="status" :class="statusType">{{ statusMsg }}</span>
      </div>

      <div v-if="loadError" class="load-error">
        <div class="load-error-text">
          <strong>Could not load groups</strong>
          <span>{{ loadError }}</span>
          <span class="load-error-hint">Saving is disabled so the existing file cannot be overwritten.</span>
        </div>
        <div class="load-error-actions">
          <button class="btn btn-muted btn-sm" @click="retryLoad">Retry</button>
          <button
            class="btn btn-muted btn-sm"
            :disabled="!backupAvailable"
            @click="restoreFromBackup"
          >Restore from backup</button>
          <button class="btn btn-danger btn-sm" @click="startFresh">Start fresh</button>
        </div>
      </div>

      <div class="app-list">
        <div
          v-for="entry in currentApps"
          :key="entry.id"
          class="app-item"
          :class="{
            selected: selectedEntryId === entry.id,
            'app-item--file': entry.type === 'file'
          }"
          @click="selectedEntryId = entry.id"
        >
          <div class="app-icon" :class="{ 'app-icon--file': entry.type === 'file' }">
            {{ entryBadge(entry) }}
          </div>
          <div class="app-info">
            <span class="app-label">{{ appName(entry.path) }}</span>
            <span
              class="app-path"
              :title="entry.type === 'file' && entry.opener ? entry.opener : undefined"
            >{{ entrySubtitle(entry) }}</span>
          </div>
          <button
            class="app-remove"
            @click.stop="selectedEntryId = entry.id; removeApp()"
            title="Remove"
          >✕</button>
        </div>

        <div v-if="currentApps.length === 0 && selectedGroup" class="empty-apps">
          No entries in this group yet
        </div>
        <div v-if="!selectedGroup" class="empty-apps">
          ← Select or create a group
        </div>
      </div>

      <div class="add-app-row">
        <p class="input-label">Entry path</p>
        <div class="type-toggle">
          <button
            class="type-btn"
            :class="{ active: entryType === 'app' }"
            @click="setEntryType('app')"
          >App</button>
          <button
            class="type-btn"
            :class="{ active: entryType === 'file' }"
            @click="setEntryType('file')"
          >File</button>
        </div>
        <div class="path-row">
          <input
            v-model="appPathInput"
            class="input"
            :placeholder="entryType === 'app' ? 'C:\\path\\to\\app.exe' : 'C:\\path\\to\\file'"
            @keyup.enter="addApp"
          />
          <div class="btn-group">
            <button class="btn btn-muted btn-sm" @click="browseForApp">{{ entryType === 'file' ? 'Browse File' : 'Browse' }}</button>
            <button
              v-if="entryType === 'app'"
              class="btn btn-muted btn-sm"
              @click.stop="toggleAppPicker"
            >Apps ▾</button>
          </div>
          <div v-if="showAppPicker" class="app-picker-panel">
            <input
              v-model="appSearchQuery"
              class="picker-search"
              placeholder="Search apps…"
              @click.stop
            />
            <div class="picker-list">
              <div v-if="loadingApps" class="picker-empty">Loading…</div>
              <button
                v-for="app in filteredApps"
                :key="app.path"
                class="picker-item"
                @click.stop="pickApp(app)"
              >
                <span class="picker-name">{{ app.name }}</span>
                <span class="picker-path">{{ app.path }}</span>
              </button>
              <div
                v-if="!loadingApps && filteredApps.length === 0"
                class="picker-empty"
              >No apps found</div>
            </div>
          </div>
        </div>

        <div v-if="entryType === 'file'" class="opener-row">
          <p class="input-label">Open with (optional)</p>
          <div class="path-row">
            <input
              v-model="openerInput"
              class="input"
              placeholder="Default app"
              @keyup.enter="addApp"
            />
            <div class="btn-group">
              <button class="btn btn-muted btn-sm" @click="browseForOpener">Browse</button>
              <button
                v-if="openerInput.trim()"
                class="btn btn-muted btn-sm"
                @click="openerInput = ''"
              >Clear</button>
            </div>
          </div>
        </div>

        <button
          class="btn btn-accent btn-sm"
          @click="addApp"
          :disabled="!selectedGroup"
        >+ Add to group</button>
      </div>

      <div class="footer">
        <div class="divider" />
        <div class="footer-actions">
          <button
            class="btn btn-muted"
            @click="createShortcut"
            :disabled="!selectedGroup || creatingShortcut"
          >
            {{ creatingShortcut ? 'Creating…' : 'Create shortcut' }}
          </button>
          <button
            class="btn btn-launch"
            @click="launchGroup"
            :disabled="!selectedGroup || currentApps.length === 0"
          >
            ▶ &nbsp;Launch group
          </button>
        </div>
      </div>

    </main>
  </div>
</template>

<style>
*, *::before, *::after { box-sizing: border-box; margin: 0; padding: 0; }

body {
  background: #13131a;
  color: #e0e0ea;
  font-family: 'Segoe UI', system-ui, sans-serif;
  font-size: 13px;
  height: 100vh;
  overflow: hidden;
}

.shell {
  display: flex;
  height: 100vh;
}

.sidebar {
  width: 210px;
  flex-shrink: 0;
  background: #0e0e16;
  display: flex;
  flex-direction: column;
  justify-content: space-between;
  padding: 20px 0 16px;
  overflow-x: hidden;
}

.sidebar-top { flex: 1; overflow-y: auto; min-height: 0; }
.sidebar-bottom { padding: 0 12px; }

.sidebar-label {
  font-size: 10px;
  letter-spacing: 0.1em;
  color: #555570;
  padding: 0 16px 8px;
}

.group-list { display: flex; flex-direction: column; }

.group-item {
  display: flex;
  align-items: center;
  gap: 6px;
  padding: 9px 16px;
  background: transparent;
  border: none;
  color: #888899;
  cursor: pointer;
  text-align: left;
  transition: background 0.12s, color 0.12s;
  width: 100%;
  min-width: 0;
  position: relative;
}
.group-item:hover { background: rgba(255,255,255,0.04); color: #c0c0d0; }
.group-item.active {
  background: rgba(115, 100, 255, 0.12);
  color: #b8b0ff;
}
.group-item.drag-over {
  border-top: 2px solid rgba(115, 100, 255, 0.6);
  background: rgba(115, 100, 255, 0.06);
}
.group-item.dragging { opacity: 0.4; }
body.dragging .group-item > * { pointer-events: none; }

.group-dot {
  width: 5px; height: 5px;
  border-radius: 50%;
  background: currentColor;
  opacity: 0.6;
  flex-shrink: 0;
}
.group-item.active .group-dot { opacity: 1; }

.group-name { flex: 1; font-size: 13px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }

.rename-input {
  flex: 1;
  min-width: 0;
  font-size: 13px;
  font-family: inherit;
  padding: 1px 4px;
  background: rgba(255,255,255,0.08);
  border: 1px solid rgba(115,100,255,0.5);
  border-radius: 4px;
  color: #d8d8e8;
  outline: none;
}

.group-badge {
  font-size: 10px;
  background: rgba(255,255,255,0.07);
  color: #666680;
  padding: 1px 6px;
  border-radius: 20px;
  flex-shrink: 0;
}
.group-item.active .group-badge {
  background: rgba(115,100,255,0.25);
  color: #9d95ee;
}

.group-menu-btn {
  background: transparent;
  border: none;
  color: #555570;
  cursor: pointer;
  padding: 2px 4px;
  border-radius: 4px;
  font-size: 14px;
  line-height: 1;
  opacity: 0;
  transition: opacity 0.12s;
}
.group-item:hover .group-menu-btn { opacity: 1; }
.group-item.active .group-menu-btn { color: #9d95ee; }
.group-menu-btn:hover { background: rgba(255,255,255,0.08); }

.group-menu {
  position: absolute;
  right: 32px;
  top: 100%;
  background: #1a1a26;
  border: 1px solid rgba(255,255,255,0.1);
  border-radius: 6px;
  z-index: 200;
  min-width: 110px;
  padding: 4px;
  box-shadow: 0 8px 24px rgba(0,0,0,0.5);
}

.menu-item {
  display: block;
  width: 100%;
  padding: 6px 12px;
  background: transparent;
  border: none;
  color: #c8c8d8;
  font-size: 12.5px;
  font-family: inherit;
  text-align: left;
  cursor: pointer;
  border-radius: 4px;
}
.menu-item:hover { background: rgba(115,100,255,0.12); }
.menu-danger { color: #d08080; }
.menu-danger:hover { background: rgba(200,60,60,0.15); }

.empty-groups {
  padding: 16px;
  color: #444458;
  font-size: 12px;
}

.sidebar-actions {
  display: flex;
  gap: 6px;
  margin-top: 8px;
}
.sidebar-actions .btn { flex: 1; }

.vdivider {
  width: 1px;
  background: rgba(255,255,255,0.06);
  flex-shrink: 0;
}

.main {
  flex: 1;
  display: flex;
  flex-direction: column;
  padding: 20px 20px 16px;
  min-width: 0;
}

.main-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  margin-bottom: 14px;
}

.main-title {
  font-size: 15px;
  font-weight: 500;
  color: #dcdce8;
}

.status {
  font-size: 12px;
  padding: 3px 10px;
  border-radius: 20px;
  white-space: pre-line;
  text-align: right;
  line-height: 1.45;
  max-width: 60%;
  overflow-wrap: anywhere;
}
.status.success { background: rgba(40,180,80,0.15); color: #7dd49a; }
.status.error   { background: rgba(220,60,60,0.15);  color: #e89090; }
.status.warning { background: rgba(230,170,60,0.15); color: #e0bd7a; }

.load-error {
  display: flex;
  align-items: flex-start;
  justify-content: space-between;
  gap: 16px;
  padding: 12px 14px;
  margin-bottom: 14px;
  border-radius: 8px;
  background: rgba(220,60,60,0.1);
  border: 1px solid rgba(220,60,60,0.32);
  color: #e89090;
}

.load-error-text {
  display: flex;
  flex-direction: column;
  gap: 3px;
  min-width: 0;
  font-size: 12px;
  overflow-wrap: anywhere;
}
.load-error-text strong { color: #f0b0b0; font-size: 13px; font-weight: 600; }
.load-error-hint { color: #b98a8a; }

.load-error-actions {
  display: flex;
  gap: 6px;
  flex-shrink: 0;
}

.app-list {
  flex: 1;
  min-height: 0;
  overflow-y: auto;
  display: flex;
  flex-direction: column;
  gap: 4px;
  margin-bottom: 6px;
}

.app-item {
  display: flex;
  align-items: center;
  gap: 12px;
  padding: 9px 12px;
  border-radius: 8px;
  background: rgba(255,255,255,0.03);
  border: 1px solid transparent;
  cursor: pointer;
  transition: all 0.12s;
}
.app-item:hover {
  background: rgba(255,255,255,0.05);
  border-color: rgba(255,255,255,0.07);
}
.app-item.selected {
  background: rgba(115,100,255,0.1);
  border-color: rgba(115,100,255,0.3);
}
.app-item--file.selected {
  background: rgba(255,160,60,0.1);
  border-color: rgba(255,160,60,0.3);
}

.app-icon {
  width: 30px; height: 30px;
  border-radius: 8px;
  background: rgba(115,100,255,0.18);
  color: #a89fff;
  display: flex; align-items: center; justify-content: center;
  font-weight: 600;
  font-size: 13px;
  flex-shrink: 0;
}
.app-icon--file {
  background: rgba(255,160,60,0.18);
  color: #f0b860;
}

.app-info { flex: 1; min-width: 0; display: flex; flex-direction: column; gap: 2px; }
.app-label { font-size: 13px; color: #d0d0e0; }
.app-path {
  font-size: 11px;
  color: #555568;
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}

.app-remove {
  opacity: 0;
  background: transparent;
  border: none;
  color: #c06060;
  cursor: pointer;
  padding: 4px 6px;
  border-radius: 5px;
  font-size: 11px;
  transition: all 0.12s;
}
.app-item:hover .app-remove { opacity: 1; }
.app-remove:hover { background: rgba(200,60,60,0.15); color: #e08080; }

.empty-apps {
  color: #404055;
  font-size: 12px;
  padding: 20px 0;
}

.add-app-row { margin-bottom: 8px; }

.input-label {
  font-size: 10px;
  letter-spacing: 0.06em;
  color: #555570;
  margin-bottom: 6px;
  text-transform: uppercase;
}

.type-toggle {
  display: flex;
  gap: 4px;
  margin-bottom: 8px;
}

.type-btn {
  flex: 1;
  padding: 6px 0;
  background: rgba(255,255,255,0.05);
  border: 1px solid rgba(255,255,255,0.09);
  border-radius: 6px;
  color: #888899;
  font-size: 12px;
  font-family: inherit;
  cursor: pointer;
  transition: all 0.12s;
}
.type-btn.active {
  background: rgba(115,100,255,0.18);
  border-color: rgba(115,100,255,0.3);
  color: #b0a8ff;
}
.type-btn:hover:not(.active) {
  background: rgba(255,255,255,0.08);
}

.path-row {
  display: flex;
  gap: 8px;
  margin-bottom: 8px;
  position: relative;
}

.footer-actions {
  display: flex;
  gap: 10px;
  margin-top: 12px;
}

.input {
  flex: 1;
  background: rgba(255,255,255,0.05);
  border: 1px solid rgba(255,255,255,0.09);
  border-radius: 7px;
  color: #d8d8e8;
  padding: 7px 10px;
  font-size: 12.5px;
  font-family: inherit;
  outline: none;
  transition: border 0.12s;
  width: 100%;
}
.input:focus { border-color: rgba(115,100,255,0.5); }
.input::placeholder { color: #404055; }

.btn {
  border: none;
  border-radius: 7px;
  padding: 8px 14px;
  font-size: 12.5px;
  font-family: inherit;
  cursor: pointer;
  transition: background 0.12s, opacity 0.12s;
  white-space: nowrap;
  color: #d8d8e8;
}
.btn:disabled { opacity: 0.35; cursor: default; }

.btn-muted   { background: rgba(255,255,255,0.07); }
.btn-muted:hover:not(:disabled) { background: rgba(255,255,255,0.11); }

.btn-danger  { background: rgba(200,55,55,0.25); color: #e09090; }
.btn-danger:hover:not(:disabled) { background: rgba(200,55,55,0.38); }

.btn-accent  { background: rgba(115,100,255,0.25); color: #b0a8ff; }
.btn-accent:hover:not(:disabled) { background: rgba(115,100,255,0.38); }

.btn-launch  {
  flex: 1.4;
  background: rgba(40,165,80,0.2);
  color: #80d4a0;
  font-weight: 600;
  font-size: 13px;
}
.btn-launch:hover:not(:disabled) { background: rgba(40,165,80,0.32); }

.btn-sm { padding: 6px 12px; font-size: 12px; }

.divider { height: 1px; background: rgba(255,255,255,0.06); margin-bottom: 12px; }

.btn-group {
  display: flex;
  gap: 4px;
  flex-shrink: 0;
}

.app-picker-panel {
  position: absolute;
  top: 100%;
  left: 0;
  right: 0;
  margin-top: 6px;
  background: #1a1a26;
  border: 1px solid rgba(255,255,255,0.1);
  border-radius: 8px;
  z-index: 100;
  display: flex;
  flex-direction: column;
  max-height: 440px;
  box-shadow: 0 8px 32px rgba(0,0,0,0.5);
}

.picker-search {
  margin: 8px;
  padding: 7px 10px;
  background: rgba(255,255,255,0.05);
  border: 1px solid rgba(255,255,255,0.09);
  border-radius: 6px;
  color: #d8d8e8;
  font-size: 12.5px;
  font-family: inherit;
  outline: none;
}
.picker-search:focus { border-color: rgba(115,100,255,0.5); }
.picker-search::placeholder { color: #404055; }

.picker-list { overflow-y: auto; max-height: 360px; }

.picker-item {
  display: flex;
  flex-direction: column;
  align-items: flex-start;
  width: 100%;
  padding: 7px 12px;
  background: transparent;
  border: none;
  color: #c8c8d8;
  cursor: pointer;
  text-align: left;
  font-family: inherit;
  gap: 1px;
}
.picker-item:hover { background: rgba(115,100,255,0.12); }

.picker-name { font-size: 13px; }
.picker-path {
  font-size: 11px;
  color: #555568;
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
  max-width: 100%;
}

.picker-empty {
  padding: 20px 12px;
  color: #444458;
  font-size: 12px;
  text-align: center;
}

::-webkit-scrollbar { width: 4px; }
::-webkit-scrollbar-track { background: transparent; }
::-webkit-scrollbar-thumb { background: rgba(255,255,255,0.1); border-radius: 4px; }
</style>
