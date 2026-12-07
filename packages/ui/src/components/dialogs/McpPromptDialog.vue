<script setup lang="ts">
import { isTauri } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import type { UnlistenFn } from '@tauri-apps/api/event';
import { computed, onBeforeUnmount, onMounted, ref, useId, watch } from 'vue';
import { answerMcpPrompt, fetchMcpPrompts, MCP_PROMPT } from '../../api/mcp';
import type { McpAccess, McpPendingPrompt } from '../../api/mcp';
import { useToasts } from '../../composables/useToasts';
import EnvBadge from '../common/EnvBadge.vue';
import Modal from '../common/Modal.vue';

/**
 * Questions MCP tools wait on (app/src-tauri/src/mcp/prompts.rs): approving
 * a project's query policy, and running a statement. Only these buttons
 * answer them; a production statement needs the connection name typed.
 */
const toasts = useToasts();
const queue = ref<McpPendingPrompt[]>([]);
const typed = ref('');
const busy = ref(false);
const descId = useId();
const inputId = useId();
let unlisten: UnlistenFn | null = null;

const current = computed(() => queue.value[0] ?? null);
const statement = computed(() => (current.value?.prompt.kind === 'statement' ? current.value.prompt : null));
const project = computed(() => (current.value?.prompt.kind === 'project' ? current.value.prompt : null));
const typing = computed(() => statement.value?.environment === 'production');
const canRun = computed(() => !typing.value || typed.value.trim() === statement.value?.connectionName);

const ACCESS: Record<McpAccess, string> = { allow: 'allowed', confirm: 'asks you first', deny: 'refused' };

async function refresh(): Promise<void> {
  try {
    queue.value = await fetchMcpPrompts();
  } catch (error: unknown) {
    toasts.pushError(error, 'Could not read the questions of an MCP client');
  }
}

async function answer(approved: boolean): Promise<void> {
  const prompt = current.value;
  if (!prompt || busy.value) return;
  busy.value = true;
  try {
    const waiting = await answerMcpPrompt(prompt.id, approved);
    if (!waiting) toasts.push('info', 'The MCP client stopped waiting; nothing ran.');
  } catch (error: unknown) {
    toasts.pushError(error, 'Could not answer the MCP client');
  } finally {
    busy.value = false;
    await refresh();
  }
}

watch(
  () => current.value?.id,
  () => {
    typed.value = '';
  },
);

onMounted(async () => {
  if (!isTauri()) return;
  unlisten = await listen(MCP_PROMPT, () => void refresh());
  await refresh();
});

onBeforeUnmount(() => {
  unlisten?.();
});
</script>

<template>
  <Modal
    v-if="project"
    :title="`Let ${project.client} query from this project?`"
    :width="600"
    role="alertdialog"
    :described-by="descId"
    @close="answer(false)"
  >
    <div class="content">
      <p
        :id="descId"
        class="lede"
      >
        <span class="mono">{{ project.policy.project }}</span> asks for access through its
        <span class="mono">.varve/mcp.json</span>. You are asked again when the file changes.
      </p>
      <p
        v-if="project.policy.description"
        class="subtle"
      >
        {{ project.policy.description }}
      </p>
      <ul
        class="rules"
        aria-label="Connections"
      >
        <li
          v-for="rule in project.policy.rules"
          :key="rule.connectionId"
        >
          <div class="rule-head">
            <strong>{{ rule.connectionName }}</strong>
            <EnvBadge :environment="rule.environment" />
          </div>
          <span>Reads {{ ACCESS[rule.read] }}, writes {{ ACCESS[rule.write] }}<template v-if="rule.databases">, databases <span class="mono">{{ rule.databases.join(', ') }}</span></template>.</span>
        </li>
      </ul>
    </div>
    <template #footer>
      <button
        type="button"
        class="btn"
        data-autofocus
        :disabled="busy"
        @click="answer(false)"
      >
        Decline
      </button>
      <button
        type="button"
        class="btn primary"
        :disabled="busy"
        @click="answer(true)"
      >
        Approve
      </button>
    </template>
  </Modal>

  <Modal
    v-else-if="statement"
    :title="`Run this on ${statement.connectionName}?`"
    :width="640"
    role="alertdialog"
    :described-by="descId"
    @close="answer(false)"
  >
    <template #badges>
      <EnvBadge :environment="statement.environment" />
    </template>
    <form
      class="content"
      @submit.prevent="canRun && answer(true)"
    >
      <p
        :id="descId"
        class="lede"
      >
        {{ statement.client }} wants to run this<template v-if="statement.database">
          in <span class="mono">{{ statement.database }}</span>
        </template>
        for <span class="mono">{{ statement.project }}</span>. {{ statement.reason }}
      </p>
      <p
        v-if="statement.destructive.length"
        class="warning"
        role="note"
      >
        Destructive: <span class="mono">{{ statement.destructive.join(', ') }}</span>
      </p>
      <pre class="sql mono">{{ statement.sql }}</pre>
      <label
        v-if="typing"
        :for="inputId"
        class="typed"
      >
        <span>Type the connection name to confirm</span>
        <input
          :id="inputId"
          v-model="typed"
          class="input mono"
          autocomplete="off"
          spellcheck="false"
          :placeholder="statement.connectionName"
        >
      </label>
    </form>
    <template #footer>
      <button
        type="button"
        class="btn"
        data-autofocus
        :disabled="busy"
        @click="answer(false)"
      >
        Don't run
      </button>
      <button
        type="button"
        class="btn danger"
        :disabled="busy || !canRun"
        @click="answer(true)"
      >
        Run
      </button>
    </template>
  </Modal>
</template>

<style scoped>
.content {
  display: flex;
  flex-direction: column;
  gap: 12px;
}

.rules {
  display: flex;
  flex-direction: column;
  gap: 8px;
  margin: 0;
  padding: 0;
  list-style: none;
}

.rules li {
  display: flex;
  flex-direction: column;
  gap: 2px;
}

.rule-head {
  display: flex;
  align-items: center;
  gap: 8px;
}

.sql {
  max-height: 280px;
  margin: 0;
  padding: 10px;
  overflow: auto;
  white-space: pre-wrap;
  border-radius: 6px;
  background: var(--surface);
}

.typed {
  display: flex;
  flex-direction: column;
  gap: 4px;
}

.warning {
  color: var(--danger);
}
</style>
