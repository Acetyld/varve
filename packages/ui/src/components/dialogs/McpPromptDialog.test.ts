import type * as McpModule from '../../api/mcp';
import { flushPromises, mount } from '@vue/test-utils';
import type { McpPendingPrompt } from '../../api/mcp';
import McpPromptDialog from './McpPromptDialog.vue';

let pending: McpPendingPrompt[] = [];
const answerMcpPrompt = vi.fn(async (id: string, _approved: boolean) => {
  pending = pending.filter((p) => p.id !== id);
  return true;
});
vi.mock('@tauri-apps/api/core', () => ({ isTauri: () => true }));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async () => () => undefined) }));
vi.mock('../../api/mcp', async (original) => ({
  ...(await original<typeof McpModule>()),
  fetchMcpPrompts: vi.fn(async () => pending),
  answerMcpPrompt: (id: string, approved: boolean) => answerMcpPrompt(id, approved),
}));

function button(label: string): HTMLButtonElement | undefined {
  return [...document.body.querySelectorAll('button')].find((b) => b.textContent?.trim() === label);
}

describe('McpPromptDialog', () => {
  beforeEach(() => {
    answerMcpPrompt.mockClear();
  });

  it('approves a project policy only through its button', async () => {
    pending = [
      {
        id: 'p1',
        prompt: {
          kind: 'project',
          client: 'claude-code',
          policy: {
            project: '/code/shop',
            hash: 'h',
            description: null,
            rules: [{ connectionId: 'c1', connectionName: 'Shop', environment: 'production', databases: null, read: 'allow', write: 'confirm' }],
          },
        },
      },
    ];
    const wrapper = mount(McpPromptDialog, { attachTo: document.body });
    await flushPromises();
    expect(document.body.textContent).toContain('/code/shop');
    expect(document.body.textContent).toContain('writes asks you first');
    button('Approve')?.click();
    await flushPromises();
    expect(answerMcpPrompt).toHaveBeenCalledWith('p1', true);
    expect(button('Approve')).toBeUndefined();
    wrapper.unmount();
  });

  it('runs a production statement only after the connection name is typed', async () => {
    pending = [
      {
        id: 'p2',
        prompt: {
          kind: 'statement',
          client: 'claude-code',
          project: '/code/shop',
          connectionId: 'c1',
          connectionName: 'Shop',
          environment: 'production',
          database: 'shop',
          sql: 'UPDATE orders SET paid = true',
          reason: 'The project policy asks you to confirm writes.',
          destructive: [],
        },
      },
    ];
    const wrapper = mount(McpPromptDialog, { attachTo: document.body });
    await flushPromises();
    expect(document.body.querySelector('pre')?.textContent).toBe('UPDATE orders SET paid = true');
    expect(button('Run')?.disabled).toBe(true);
    const input = document.body.querySelector<HTMLInputElement>('input');
    if (!input) throw new Error('no input for the connection name');
    input.value = 'Shop';
    input.dispatchEvent(new Event('input'));
    await flushPromises();
    expect(button('Run')?.disabled).toBe(false);
    button('Run')?.click();
    await flushPromises();
    expect(answerMcpPrompt).toHaveBeenCalledWith('p2', true);
    wrapper.unmount();
  });

  it('declines a statement', async () => {
    pending = [
      {
        id: 'p3',
        prompt: {
          kind: 'statement',
          client: 'claude-code',
          project: '/code/shop',
          connectionId: 'c1',
          connectionName: 'Shop dev',
          environment: 'development',
          database: null,
          sql: 'DELETE FROM carts',
          reason: 'It contains destructive statements, and the connection confirms those.',
          destructive: ['DeleteAll'],
        },
      },
    ];
    const wrapper = mount(McpPromptDialog, { attachTo: document.body });
    await flushPromises();
    expect(document.body.textContent).toContain('DeleteAll');
    button("Don't run")?.click();
    await flushPromises();
    expect(answerMcpPrompt).toHaveBeenCalledWith('p3', false);
    wrapper.unmount();
  });
});
