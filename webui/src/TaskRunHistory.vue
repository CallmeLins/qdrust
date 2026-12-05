<script setup lang="ts">
import { Activity, ArrowLeft, Bell, FileText, RefreshCw, Trash2, X } from "@lucide/vue";
import type { Run, Task } from "./api";
import { t } from "./i18n";
import { formatRunTime } from "./utils";

defineProps<{
  task: Task | null;
  runs: Run[];
  failureTraceLoading: boolean;
  runStatusClass: (status: string) => string;
  runStatusLabel: (status: string) => string;
  runLogText: (run: Run) => string;
}>();
const emit = defineEmits<{
  back: [];
  refresh: [];
  failureTrace: [];
  clear: [];
  deliveries: [run: Run];
  cancel: [run: Run];
  remove: [run: Run];
}>();
</script>

<template>
  <div class="page">
    <section class="page-heading">
      <div><h1>{{ t('runHistory') }}</h1><p v-if="task">{{ task.name }}</p></div>
      <button class="secondary-button" @click="emit('back')"><ArrowLeft :size="16" />{{ t('back') }}</button>
    </section>
    <section class="task-section">
      <div class="toolbar">
        <span class="run-toolbar">
          <button class="icon-button" :title="t('refresh')" @click="emit('refresh')"><RefreshCw :size="18" /></button>
          <button class="icon-button" type="button" :title="t('latestFailureLogHint')" :disabled="failureTraceLoading" @click="emit('failureTrace')"><FileText :size="18" /></button>
          <button class="icon-button" :title="t('clearRuns')" @click="emit('clear')"><Trash2 :size="18" /></button>
        </span>
      </div>
      <div v-if="!runs.length" class="empty-state"><Activity :size="24" /><h2>{{ t('noRuns') }}</h2></div>
      <div v-else class="table-wrap">
        <table>
          <thead><tr>
            <th>{{ t('time') }}</th><th>{{ t('status') }}</th><th class="run-log-col">{{ t('log') }}</th><th>{{ t('manage') }}</th>
          </tr></thead>
          <tbody>
            <tr v-for="run in runs" :key="run.id">
              <td class="run-time">{{ formatRunTime(run.started_at ?? run.created_at, undefined, task?.timezone || undefined) }}</td>
              <td><strong :class="runStatusClass(run.status)">{{ runStatusLabel(run.status) }}</strong></td>
              <td class="run-log-col"><span class="run-log">{{ runLogText(run) }}</span></td>
              <td class="row-actions">
                <button class="icon-button" :title="t('deliveryLedger')" @click="emit('deliveries', run)"><Bell :size="15" /></button>
                <button v-if="['pending','leased','running'].includes(run.status)" class="icon-button" :title="t('cancelRun')" @click="emit('cancel', run)"><X :size="15" /></button>
                <button class="icon-button" :title="t('deleteRun')" @click="emit('remove', run)"><Trash2 :size="15" /></button>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
    </section>
  </div>
</template>
