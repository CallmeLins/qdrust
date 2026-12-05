<script setup lang="ts">
import { Play, Plus, X } from "@lucide/vue";
import type { NotificationChannel, TemplateTestResult } from "./api";
import Dropdown, { type DropdownOption } from "./Dropdown.vue";
import { t } from "./i18n";

export interface TaskForm {
  id: number | null;
  name: string;
  cron: string;
  scheduleTime: string;
  scheduleDays: string;
  scheduleAdvanced: boolean;
  randomDelay: string;
  disabled: boolean;
  grp: string;
  templateId: number | null;
  timeoutSeconds: string;
  retryCount: string;
  retryInterval: string;
  priority: string;
  timezone: string;
  proxy: string;
  variables: { name: string; value: string }[];
}

const taskForm = defineModel<TaskForm>({ required: true });
const notifyEnabled = defineModel<boolean>("notifyEnabled", { required: true });
defineProps<{
  templateDropdownOptions: DropdownOption[];
  timezoneDropdownOptions: DropdownOption[];
  taskGroups: string[];
  enabledChannels: NotificationChannel[];
  notifyChannelIds: number[];
  channelKindLabel: (kind: string) => string;
  testing: boolean;
  testResult: TemplateTestResult | null;
}>();
const emit = defineEmits<{
  close: [];
  submit: [];
  templatePicked: [];
  toggleNotifyChannel: [id: number];
  test: [];
}>();
</script>

<template>
  <div class="modal-backdrop" @click.self="emit('close')">
    <form class="modal" role="dialog" aria-modal="true" aria-labelledby="task-form-title" @submit.prevent="emit('submit')">
      <div class="modal-header">
        <div><h2 id="task-form-title">{{ taskForm.id ? t('editTask') : t('newTask') }}</h2></div>
        <button class="icon-button" type="button" :title="t('close')" @click="emit('close')"><X :size="20" /></button>
      </div>
      <label>{{ t('taskName') }}<input v-model="taskForm.name" required maxlength="100" /></label>
      <label>{{ t('template') }}
        <Dropdown v-model="taskForm.templateId" :options="templateDropdownOptions" :placeholder="t('selectTemplate')" filterable :filter-placeholder="t('templateFilterPlaceholder')" :filter-empty-label="t('filterNoMatch')" @change="emit('templatePicked')" />
      </label>
      <small v-if="taskForm.templateId == null && taskForm.id == null" class="kv-hint">{{ t('templateRequiredHint') }}</small>
      <div class="schedule-head">
        <span>{{ t('scheduleMode') }}</span>
        <div class="seg" role="group">
          <button type="button" :class="{ active: !taskForm.scheduleAdvanced }" :aria-pressed="!taskForm.scheduleAdvanced" @click="taskForm.scheduleAdvanced = false">{{ t('scheduleVisual') }}</button>
          <button type="button" :class="{ active: taskForm.scheduleAdvanced }" :aria-pressed="taskForm.scheduleAdvanced" @click="taskForm.scheduleAdvanced = true">{{ t('scheduleCronMode') }}</button>
        </div>
      </div>
      <div class="form-row schedule-fields">
        <template v-if="!taskForm.scheduleAdvanced">
          <label>{{ t('scheduleEveryDays') }}<input v-model="taskForm.scheduleDays" type="number" min="1" max="366" /></label>
          <label>{{ t('scheduleTime') }}<input v-model="taskForm.scheduleTime" type="time" step="1" required /></label>
        </template>
        <label v-else class="field-full">{{ t('cron') }}<input v-model="taskForm.cron" required placeholder="0 0 8 * * * *" /></label>
      </div>
      <div class="form-row schedule-fields">
        <label>{{ t('randomDelayMax') }}<input v-model="taskForm.randomDelay" type="number" min="0" max="604800" placeholder="0" /></label>
      </div>
      <small class="kv-hint">{{ taskForm.scheduleAdvanced ? t('scheduleCronHint') : t('scheduleHint') }}</small>
      <label>{{ t('group') }}<input v-model="taskForm.grp" list="grp-options" :placeholder="t('group')" /></label>
      <datalist id="grp-options"><option v-for="group in taskGroups" :key="group" :value="group" /></datalist>
      <div class="form-row form-row-4">
        <label :title="t('timeoutSecondsHint')">{{ t('timeoutSeconds') }}<input v-model="taskForm.timeoutSeconds" type="number" min="1" placeholder="30" /></label>
        <label :title="t('retryCountHint')">{{ t('retryCount') }}<input v-model="taskForm.retryCount" type="number" placeholder="0" /></label>
        <label :title="t('retryIntervalHint')">{{ t('retryInterval') }}<input v-model="taskForm.retryInterval" type="number" min="1" placeholder="60" /></label>
        <label :title="t('priorityHint')">{{ t('priority') }}<input v-model="taskForm.priority" type="number" placeholder="0" /></label>
      </div>
      <small class="kv-hint">{{ t('taskNumericHint') }}</small>
      <label :title="t('timezoneHint')">{{ t('timezone') }}
        <Dropdown v-model="taskForm.timezone" :options="timezoneDropdownOptions" />
      </label>
      <label :title="t('taskProxyHint')">{{ t('proxy') }}
        <input v-model="taskForm.proxy" placeholder="http://127.0.0.1:8080" />
      </label>
      <small class="kv-hint">{{ t('taskProxyHint') }}</small>
      <label class="kv-label">{{ t('variables') }}
        <span class="kv-rows">
          <span v-for="(row, index) in taskForm.variables" :key="index" class="kv-row">
            <span v-if="row.name === 'username' || row.name === 'password'" class="credential-label">{{ row.name === 'username' ? t('username') : t('password') }}</span>
            <input v-else v-model="row.name" :placeholder="t('variableName')" />
            <input v-model="row.value" :type="row.name === 'password' ? 'password' : 'text'" :placeholder="row.name === 'username' ? t('username') : row.name === 'password' ? t('password') : t('variableValue')" :autocomplete="row.name === 'password' ? 'current-password' : 'off'" />
            <button class="icon-button" type="button" :title="t('delete')" @click="taskForm.variables.splice(index, 1)"><X :size="14" /></button>
          </span>
          <button class="secondary-button kv-add" type="button" @click="taskForm.variables.push({ name: '', value: '' })"><Plus :size="14" />{{ t('addVariable') }}</button>
        </span>
        <small class="kv-hint">{{ taskForm.templateId ? t('templateVarsHint') : t('variablesHint') }}</small>
      </label>
      <div class="notify-block field-wide">
        <label class="checkbox"><input v-model="notifyEnabled" type="checkbox" />{{ t('taskNotifyEnable') }}</label>
        <div v-if="notifyEnabled" class="check-list notify-channels">
          <label v-for="channel in enabledChannels" :key="channel.id" class="check-row">
            <input type="checkbox" :checked="notifyChannelIds.includes(channel.id)" @change="emit('toggleNotifyChannel', channel.id)" />
            <span class="check-row-name">{{ channel.name }}</span>
            <span class="chip">{{ channelKindLabel(channel.kind) }}</span>
          </label>
          <div v-if="enabledChannels.length === 0" class="muted">{{ t('notifyNoChannels') }}</div>
        </div>
        <small v-if="notifyEnabled" class="kv-hint">{{ t('taskNotifyHint') }}</small>
      </div>
      <label class="checkbox"><input v-model="taskForm.disabled" type="checkbox" />{{ t('createPaused') }}</label>
      <div v-if="testing || testResult" class="template-test">
        <div class="template-test-head">
          <strong>{{ t('templateTestResult') }}</strong>
          <span v-if="testing" class="muted">{{ t('templateTestRunning') }}</span>
          <span v-else-if="testResult?.log" class="muted">{{ testResult.log }}</span>
        </div>
        <ol v-if="testResult?.steps?.length" class="template-test-steps">
          <li v-for="step in testResult.steps" :key="step.index">
            <span class="chip" :class="{ 'chip-ok': step.status < 400 }">{{ step.status }}</span>
            <code>{{ step.url }}</code>
            <span class="muted">{{ step.body_size }} B</span>
          </li>
        </ol>
        <p v-else-if="testResult" class="muted">{{ t('templateTestNoSteps') }}</p>
      </div>
      <div class="modal-actions">
        <button v-if="taskForm.templateId != null" class="secondary-button" type="button" :disabled="testing" @click="emit('test')"><Play :size="14" />{{ testing ? t('templateTestRunning') : t('templateTest') }}</button>
        <button class="secondary-button" type="button" @click="emit('close')">{{ t('cancel') }}</button>
        <button class="primary-button" type="submit">{{ taskForm.id ? t('saveTask') : t('createTask') }}</button>
      </div>
    </form>
  </div>
</template>
