/**
 * Core Plugins Integration Tests
 *
 * Tests the core plugin definitions and their integration with the unified
 * plugin registry system. Ensures all built-in node types work correctly.
 *
 * Tests follow the official NodeSpace testing guide patterns.
 */

import { describe, it, expect, beforeAll, beforeEach, afterEach, vi } from 'vitest';
import { PluginRegistry } from '$lib/plugins/plugin-registry';
import {
  textNodePlugin,
  headerNodePlugin,
  taskNodePlugin,
  issueNodePlugin,
  dateNodePlugin,
  aiChatNativeNodePlugin,
  aiChatPtyNodePlugin,
  aiChatAcpNodePlugin,
  corePlugins,
  registerCorePlugins,
  registerExternalPlugin
} from '$lib/plugins/core-plugins';
import type { NodeViewerComponent, NodeReferenceComponent } from '$lib/plugins/types';
import { patternSplitter } from '$lib/patterns/splitter';
import { setTypeResolver } from '$lib/types/core-node-types';
import type { SchemaField } from '$lib/types/schema-node';
import { buildSchemaField } from '../helpers/builders';

describe('Core Plugins Integration', () => {
  let registry: PluginRegistry;

  beforeEach(() => {
    registry = new PluginRegistry();
  });

  afterEach(() => {
    registry.clear();
  });

  describe('Individual Core Plugin Definitions', () => {
    it('should have valid textNodePlugin definition', () => {
      expect(textNodePlugin.id).toBe('text');
      expect(textNodePlugin.name).toBe('Text Node');
      expect(textNodePlugin.version).toBe('1.0.0');
      expect(textNodePlugin.config.slashCommands).toHaveLength(1); // just text command
      // Text nodes use BaseNodeViewer (default) - no custom viewer needed
      expect(textNodePlugin.viewer).toBeUndefined();
      expect(textNodePlugin.node).toBeDefined(); // Has node component instead
      expect(textNodePlugin.reference).toBeDefined();

      const textCommand = textNodePlugin.config.slashCommands[0];
      expect(textCommand.id).toBe('text');
    });

    it('should have valid headerNodePlugin definition', () => {
      expect(headerNodePlugin.id).toBe('header');
      expect(headerNodePlugin.name).toBe('Header Node');
      expect(headerNodePlugin.version).toBe('1.0.0');
      expect(headerNodePlugin.config.slashCommands).toHaveLength(3); // h1, h2, h3
      expect(headerNodePlugin.node).toBeDefined(); // Header uses 'node' not 'viewer'
      expect(headerNodePlugin.reference).toBeDefined();

      // Check header commands
      const commands = headerNodePlugin.config.slashCommands;
      expect(commands.find((cmd) => cmd.id === 'header1')).toBeDefined();
      expect(commands.find((cmd) => cmd.id === 'header2')).toBeDefined();
      expect(commands.find((cmd) => cmd.id === 'header3')).toBeDefined();
      expect(commands.find((cmd) => cmd.shortcut === '#')).toBeDefined();
    });

    it('should have valid taskNodePlugin definition', () => {
      expect(taskNodePlugin.id).toBe('task');
      expect(taskNodePlugin.name).toBe('Task Node');
      expect(taskNodePlugin.config.slashCommands).toHaveLength(1);
      // Task nodes have TaskNodeViewer for task-specific UI
      expect(taskNodePlugin.viewer).toBeDefined();
      expect(taskNodePlugin.node).toBeDefined(); // Has node component instead
      expect(taskNodePlugin.reference).toBeDefined();

      const taskCommand = taskNodePlugin.config.slashCommands[0];
      expect(taskCommand.shortcut).toBeUndefined();
      expect(taskCommand.contentTemplate).toBe('');
    });

    it('should have valid dateNodePlugin definition', () => {
      expect(dateNodePlugin.id).toBe('date');
      expect(dateNodePlugin.name).toBe('Date Node');
      expect(dateNodePlugin.config.slashCommands).toHaveLength(0);
      expect(dateNodePlugin.node).toBeDefined(); // DateNode is a node component, not a viewer
      expect(dateNodePlugin.reference).toBeDefined();
      // Date nodes do not have slash commands - they exist implicitly for all dates
    });

    it('should have valid aiChatNativeNodePlugin definition', () => {
      expect(aiChatNativeNodePlugin.id).toBe('ai-chat-native');
      expect(aiChatNativeNodePlugin.name).toBe('AI Chat');
      expect(aiChatNativeNodePlugin.description).toBe('AI conversation node');
      expect(aiChatNativeNodePlugin.viewer?.lazyLoad).toBeDefined();
    });

    it('should have valid aiChatPtyNodePlugin definition', () => {
      expect(aiChatPtyNodePlugin.id).toBe('ai-chat-pty');
      expect(aiChatPtyNodePlugin.viewer?.lazyLoad).toBeDefined();
    });

    it('should have valid aiChatAcpNodePlugin definition', () => {
      expect(aiChatAcpNodePlugin.id).toBe('ai-chat-acp');
      expect(aiChatAcpNodePlugin.viewer?.lazyLoad).toBeDefined();
    });

    it.each([
      ['ai-chat-native', aiChatNativeNodePlugin],
      ['ai-chat-pty', aiChatPtyNodePlugin],
      ['ai-chat-acp', aiChatAcpNodePlugin]
    ])('the %s plugin carries the rules every chat shares', (_id, plugin) => {
      // Entity types are not slash-creatable — chats are created via the
      // sidebar's dedicated "AI Chats" section ("+ New chat").
      expect(plugin.config.slashCommands).toHaveLength(0);
      // The conversation lives outside .content — must be protected from a
      // start-of-node Backspace deleting the whole node, and from absorbing a
      // Backspace-merge from the node below.
      expect(plugin.deletableViaBackspace).toBe(false);
      expect(plugin.acceptsContentMerge).toBe(false);
      expect(plugin.reference).toBeDefined();
    });

    it('registers no plugin for the abstract ai-chat base', () => {
      expect(corePlugins.map((p) => p.id)).not.toContain('ai-chat');
    });

    it('gives each chat subtype its own viewer', () => {
      const loaders = [aiChatNativeNodePlugin, aiChatPtyNodePlugin, aiChatAcpNodePlugin].map(
        (p) => p.viewer?.lazyLoad
      );
      expect(new Set(loaders).size).toBe(3);
    });
  });

  describe('Core Plugins Collection', () => {
    it('should export all core plugins in corePlugins array', () => {
      expect(corePlugins).toHaveLength(18); // text, header, task, issue, checkbox, date, code-block, quote-block, ordered-list, horizontal-line, table, query, collection, play, ai-chat-native, ai-chat-pty, ai-chat-acp, person
      expect(corePlugins).toContain(textNodePlugin);
      expect(corePlugins).toContain(headerNodePlugin);
      expect(corePlugins).toContain(taskNodePlugin);
      expect(corePlugins).toContain(dateNodePlugin);
      expect(corePlugins).toContain(aiChatNativeNodePlugin);
      expect(corePlugins).toContain(aiChatPtyNodePlugin);
      expect(corePlugins).toContain(aiChatAcpNodePlugin);
    });

    it('should have unique plugin IDs', () => {
      const ids = corePlugins.map((plugin) => plugin.id);
      const uniqueIds = new Set(ids);

      expect(ids.length).toBe(uniqueIds.size);
    });
  });

  describe('Core Plugin Registration', () => {
    it('should register all core plugins successfully', () => {
      registerCorePlugins(registry);

      expect(registry.getAllPlugins()).toHaveLength(18); // text, header, task, issue, checkbox, date, code-block, quote-block, ordered-list, horizontal-line, table, query, collection, play, ai-chat-native, ai-chat-pty, ai-chat-acp, person

      // Verify each core plugin is registered
      for (const plugin of corePlugins) {
        expect(registry.hasPlugin(plugin.id)).toBe(true);
        expect(registry.isEnabled(plugin.id)).toBe(true);
      }
    });

    it('should register with correct statistics', () => {
      registerCorePlugins(registry);

      // Verify registration statistics through the registry API
      // Note: Logger output is intentionally silenced during tests
      const stats = registry.getStats();
      expect(stats.pluginsCount).toBe(18); // text, header, task, issue, checkbox, date, code-block, quote-block, ordered-list, horizontal-line, table, query, collection, play, ai-chat-native, ai-chat-pty, ai-chat-acp, person
      expect(stats.slashCommandsCount).toBe(11); // text: 1, header: 3, task: 1, checkbox: 1, code-block: 1, quote-block: 1, ordered-list: 1, horizontal-line: 1, table: 1, query: 0 (no slash command), collection: 0, date: 0, ai-chat-native: 0, ai-chat-pty: 0, person: 0 (entity types are not slash-creatable)
      expect(stats.viewersCount).toBe(9); // date, task, issue, collection, query, play, ai-chat-native, ai-chat-pty, and ai-chat-acp have custom viewers
      expect(stats.referencesCount).toBe(18); // all plugins have references
    });

    it('should provide correct slash command count', () => {
      registerCorePlugins(registry);

      const stats = registry.getStats();

      // text: 1, header: 3, task: 1, checkbox: 1, code-block: 1, quote-block: 1, ordered-list: 1, horizontal-line: 1, table: 1, query: 0 (no slash command), date: 0, collection: 0, ai-chat-native: 0, ai-chat-pty: 0, person: 0 (entity types are not slash-creatable) = 11 total
      expect(stats.slashCommandsCount).toBe(11);
    });

    it('should provide all slash commands with proper inheritance', () => {
      registerCorePlugins(registry);

      const commands = registry.getAllSlashCommands();

      expect(commands).toHaveLength(11); // text, header1-3, task, checkbox, code, quote, ordered-list, hr, table (query, ai-chat-native, ai-chat-pty, person, collection, date have no slash command)

      // Verify text node commands from BasicNodeTypeRegistry work
      const textCommands = commands.filter((cmd) =>
        ['text', 'header1', 'header2', 'header3'].includes(cmd.id)
      );
      expect(textCommands).toHaveLength(4);

      // Verify other core commands
      expect(commands.find((cmd) => cmd.id === 'task')).toBeDefined();
      // Date nodes do not have slash commands - they are created through other mechanisms
    });
  });

  describe('Plugin Component Resolution', () => {
    beforeEach(() => {
      registerCorePlugins(registry);
    });

    // date-node-viewer.svelte and task-node-viewer.svelte both pull in
    // BaseNodeViewer (packages/desktop-app/src/lib/design/components/base-node-viewer.svelte,
    // ~1500 lines with ~20 direct imports of its own). The first dynamic
    // import() of either component pays the one-time cost of transforming
    // that whole subtree; every import() after that resolves from Vite's
    // module cache in well under a millisecond, since `date`/`task`'s
    // `viewer.lazyLoad` closures (registered by reference via
    // registerCorePlugins) are the exact same import() calls made here.
    // Measured locally: ~2.1-2.3s idle, up to ~4.5s under heavy concurrent
    // CPU load (8-way contention on a 10-core machine) — i.e. genuine,
    // load-sensitive compile work, not a hang. Warming it here means the
    // assertions below measure only the (already-warm) resolution itself,
    // so the default 5s testTimeout stays a meaningful regression guard
    // instead of racing a one-time compile cost that has no headroom left
    // under load. The 30s hook timeout is generous on purpose: this warm-up
    // is explicitly the place that absorbs the compile cost, not the test.
    beforeAll(async () => {
      await Promise.all([
        dateNodePlugin.viewer?.lazyLoad?.(),
        taskNodePlugin.viewer?.lazyLoad?.()
      ]);
    }, 30000);

    it('should resolve viewer components for plugins with viewers', async () => {
      // date and task have custom viewers (TaskNodeViewer)
      const viewerPlugins = ['date', 'task'];

      for (const pluginId of viewerPlugins) {
        expect(registry.hasViewer(pluginId)).toBe(true);

        const viewer = await registry.getViewer(pluginId);
        expect(viewer).toBeDefined();
      }

      // These plugins intentionally have no custom viewer - they use BaseNodeViewer
      const noViewerPlugins = ['text'];
      for (const pluginId of noViewerPlugins) {
        expect(registry.hasViewer(pluginId)).toBe(false);

        const viewer = await registry.getViewer(pluginId);
        expect(viewer).toBeNull();
      }
    });

    it('should resolve reference components for all plugins', () => {
      for (const plugin of corePlugins) {
        expect(registry.hasReferenceComponent(plugin.id)).toBe(true);

        const reference = registry.getReferenceComponent(plugin.id);
        expect(reference).toBeDefined();
      }
    });
  });

  describe('Slash Command Integration', () => {
    beforeEach(() => {
      registerCorePlugins(registry);
    });

    it('should find all core slash commands', () => {
      const expectedCommands = [
        'text',
        'header1',
        'header2',
        'header3', // text plugin
        'task' // task plugin
        // date plugin has no slash commands
      ];

      for (const commandId of expectedCommands) {
        const command = registry.findSlashCommand(commandId);
        expect(command).toBeDefined();
        expect(command?.id).toBe(commandId);
      }
    });

    it('should filter commands correctly', () => {
      // Test header command filtering
      const headerCommands = registry.filterSlashCommands('header');
      expect(headerCommands).toHaveLength(3);
      expect(headerCommands.every((cmd) => cmd.name.includes('Header'))).toBe(true);

      // Test task command filtering
      const taskCommands = registry.filterSlashCommands('task');
      expect(taskCommands).toHaveLength(1);
      expect(taskCommands[0].id).toBe('task');
    });

    it('should provide commands with proper shortcuts', () => {
      const headerCommands = registry.filterSlashCommands('header');

      expect(headerCommands.find((cmd) => cmd.shortcut === '#')).toBeDefined();
      expect(headerCommands.find((cmd) => cmd.shortcut === '##')).toBeDefined();
      expect(headerCommands.find((cmd) => cmd.shortcut === '###')).toBeDefined();

      const taskCommand = registry.findSlashCommand('task');
      expect(taskCommand?.shortcut).toBeUndefined();

      const checkboxCommand = registry.findSlashCommand('checkbox');
      expect(checkboxCommand?.shortcut).toBe('- [ ] ');
    });
  });

  describe('External Plugin Registration', () => {
    it('should register external plugin successfully', () => {
      const externalPlugin = {
        id: 'whiteboard',
        name: 'WhiteBoard Node',
        description: 'Interactive whiteboard with drawing tools',
        version: '1.0.0',
        config: {
          slashCommands: [
            {
              id: 'whiteboard',
              name: 'WhiteBoard',
              description: 'Create an interactive whiteboard',
              contentTemplate: ''
            }
          ],
        },
        viewer: {
          lazyLoad: () => Promise.resolve({ default: vi.fn() as unknown as NodeViewerComponent })
        },
        reference: {
          component: vi.fn() as unknown as NodeReferenceComponent
        }
      };

      registerExternalPlugin(registry, externalPlugin);

      // Verify the plugin was registered successfully
      // Note: Logger output is intentionally silenced during tests
      expect(registry.hasPlugin('whiteboard')).toBe(true);
      expect(registry.isEnabled('whiteboard')).toBe(true);

      // Verify slash command is available
      const command = registry.findSlashCommand('whiteboard');
      expect(command).toBeDefined();
      expect(command?.name).toBe('WhiteBoard');
    });

    it('should work alongside core plugins', () => {
      registerCorePlugins(registry);

      const initialCount = registry.getAllPlugins().length;

      const externalPlugin = {
        id: 'custom-node',
        name: 'Custom Node',
        description: 'Custom external node type',
        version: '2.0.0',
        config: {
          slashCommands: [
            {
              id: 'custom',
              name: 'Custom',
              description: 'Create custom node',
              contentTemplate: ''
            }
          ]
        }
      };

      registerExternalPlugin(registry, externalPlugin);

      expect(registry.getAllPlugins()).toHaveLength(initialCount + 1);
      expect(registry.getAllSlashCommands()).toHaveLength(12); // 11 core + 1 external
    });
  });

  describe('Plugin State Management', () => {
    beforeEach(() => {
      registerCorePlugins(registry);
    });

    it('should disable individual core plugins', () => {
      expect(registry.isEnabled('text')).toBe(true);

      registry.setEnabled('text', false);

      expect(registry.isEnabled('text')).toBe(false);

      // Should reduce available commands
      const commands = registry.getAllSlashCommands();
      expect(commands.find((cmd) => cmd.id === 'text')).toBeUndefined();

      // Header commands should still be available (separate plugin)
      expect(commands.find((cmd) => cmd.id === 'header1')).toBeDefined();
    });

    it('should re-enable disabled plugins', () => {
      registry.setEnabled('task', false);
      expect(registry.findSlashCommand('task')).toBeNull();

      registry.setEnabled('task', true);
      expect(registry.findSlashCommand('task')).toBeDefined();
    });

    it('should handle registry clearing', () => {
      expect(registry.getAllPlugins()).toHaveLength(18); // text, header, task, issue, checkbox, date, code-block, quote-block, ordered-list, horizontal-line, table, query, collection, play, ai-chat-native, ai-chat-pty, ai-chat-acp, person

      registry.clear();

      expect(registry.getAllPlugins()).toHaveLength(0);
      expect(registry.getAllSlashCommands()).toHaveLength(0);
    });
  });

  describe('Task Node extractMetadata', () => {
    afterEach(() => setTypeResolver(() => undefined));
    it('should extract status from top-level field (TaskNode format)', () => {
      // TaskNode format: status is at top level (from typed APIs like updateTaskNode)
      const node = {
        nodeType: 'task',
        status: 'in_progress',
        priority: 'high',
        properties: {}
      };

      const metadata = taskNodePlugin.extractMetadata!(node);

      expect(metadata.taskState).toBe('inProgress');
      expect(metadata.status).toBe('in_progress');
      expect(metadata.priority).toBe('high');
    });

    it('never reads core fields from properties', () => {
      // Every transport delivers a task's core fields top-level; `properties`
      // holds extension fields only, so a same-named key there is not a status.
      const node = {
        nodeType: 'task',
        properties: {
          status: 'done',
          priority: 'low'
        }
      };

      const metadata = taskNodePlugin.extractMetadata!(node);

      expect(metadata.taskState).toBe('pending');
      expect(metadata.status).toBeUndefined();
      expect(metadata.priority).toBeUndefined();
    });

    it('should prefer top-level status over properties.status', () => {
      // When both exist, top-level takes precedence
      const node = {
        nodeType: 'task',
        status: 'open',
        properties: {
          status: 'done' // This should be ignored
        }
      };

      const metadata = taskNodePlugin.extractMetadata!(node);

      expect(metadata.taskState).toBe('pending');
      expect(metadata.status).toBe('open');
    });

    it('should map all status values to correct taskState', () => {
      const statusMappings = [
        { status: 'open', expectedTaskState: 'pending' },
        { status: 'OPEN', expectedTaskState: 'pending' },
        { status: 'in_progress', expectedTaskState: 'inProgress' },
        { status: 'IN_PROGRESS', expectedTaskState: 'inProgress' },
        { status: 'needs_input', expectedTaskState: 'pending' },
        { status: 'NEEDS_INPUT', expectedTaskState: 'pending' },
        { status: 'in_review', expectedTaskState: 'inProgress' },
        { status: 'IN_REVIEW', expectedTaskState: 'inProgress' },
        { status: 'done', expectedTaskState: 'completed' },
        { status: 'DONE', expectedTaskState: 'completed' },
        { status: 'cancelled', expectedTaskState: 'completed' },
        { status: 'CANCELLED', expectedTaskState: 'completed' },
        { status: undefined, expectedTaskState: 'pending' }
      ];

      for (const { status, expectedTaskState } of statusMappings) {
        const node = {
          nodeType: 'task',
          status,
          properties: {}
        };

        const metadata = taskNodePlugin.extractMetadata!(node);
        expect(metadata.taskState).toBe(expectedTaskState);
      }
    });

    it('shows each started issue status as in progress, and an issue is a task row otherwise', () => {
      // The mapping is the schema's: the issue declares what each of its own
      // statuses reads as on a task, and a status a user adds is covered too.
      const status = (extra: Array<{ value: string; label: string; mapsTo: string }>) =>
        [
          buildSchemaField({
            name: 'status',
            friendlyName: 'Status',
            type: 'enum',
            protection: 'core',
            indexed: true,
            coreValues: [
              { value: 'open', label: 'Open' },
              { value: 'in_progress', label: 'In Progress' },
              { value: 'needs_input', label: 'Needs Input' },
              { value: 'in_review', label: 'In Review' },
              { value: 'done', label: 'Done' },
              { value: 'cancelled', label: 'Cancelled' },
              ...extra
            ]
          })
        ] satisfies SchemaField[];
      const declared: Record<string, { extends?: string; fields: SchemaField[] }> = {
        task: { fields: status([]) },
        issue: {
          extends: 'task',
          fields: status([
            { value: 'changes_requested', label: 'Changes Requested', mapsTo: 'in_progress' },
            { value: 'ready_to_merge', label: 'Ready to Merge', mapsTo: 'in_review' },
            { value: 'qa', label: 'QA', mapsTo: 'ready_to_merge' },
            { value: 'shelved', label: 'Shelved', mapsTo: 'cancelled' }
          ])
        }
      };
      setTypeResolver((id) => declared[id]);
      const states = [
        ['qa', 'inProgress'],
        ['shelved', 'completed'],
        ['open', 'pending'],
        ['in_progress', 'inProgress'],
        ['needs_input', 'pending'],
        ['in_review', 'inProgress'],
        ['changes_requested', 'inProgress'],
        ['ready_to_merge', 'inProgress'],
        ['done', 'completed'],
        ['cancelled', 'completed']
      ];
      for (const [status, expected] of states) {
        const metadata = issueNodePlugin.extractMetadata!({
          nodeType: 'issue',
          status,
          properties: { 'estimate': 3 }
        });
        expect(metadata.taskState, status).toBe(expected);
        expect(metadata.status).toBe(status);
        expect(metadata['estimate']).toBe(3);
      }
      // A click on the icon writes the status a task's click writes.
      for (const state of ['pending', 'inProgress', 'completed']) {
        expect(issueNodePlugin.mapStateToSchema!(state, 'status')).toBe(
          taskNodePlugin.mapStateToSchema!(state, 'status')
        );
      }
      // A plain task has none of an issue's statuses: one it does not declare
      // shows as not started.
      expect(
        taskNodePlugin.extractMetadata!({ nodeType: 'task', status: 'changes_requested' }).taskState
      ).toBe('pending');
      // Created from the type's view or by an agent, never typed mid-outline.
      expect(issueNodePlugin.config.slashCommands).toHaveLength(0);
      expect(issueNodePlugin.node && issueNodePlugin.viewer && issueNodePlugin.schemaForm).toBeTruthy();
    });

    it('should handle missing properties gracefully', () => {
      const node = {
        nodeType: 'task'
        // No status, no properties
      };

      const metadata = taskNodePlugin.extractMetadata!(node);

      expect(metadata.taskState).toBe('pending');
      expect(metadata.status).toBeUndefined();
    });

    it('should include all properties in returned metadata', () => {
      const node = {
        nodeType: 'task',
        status: 'open',
        priority: 'medium',
        properties: {
          dueDate: '2025-12-31',
          customField: 'custom-value'
        }
      };

      const metadata = taskNodePlugin.extractMetadata!(node);

      expect(metadata.taskState).toBe('pending');
      expect(metadata.status).toBe('open');
      expect(metadata.priority).toBe('medium');
      expect(metadata.dueDate).toBe('2025-12-31');
      expect(metadata.customField).toBe('custom-value');
    });
  });

  describe('Backward Compatibility', () => {
    it('should maintain all functionality from old BasicNodeTypeRegistry', () => {
      registerCorePlugins(registry);

      // Verify all original BasicNodeTypeRegistry node types are present
      const expectedNodeTypes = ['text', 'task'];

      for (const nodeType of expectedNodeTypes) {
        expect(registry.hasPlugin(nodeType)).toBe(true);
        expect(registry.findSlashCommand(nodeType)).toBeDefined();
      }

      // Verify header commands from BasicNodeTypeRegistry are present
      const headerCommands = ['header1', 'header2', 'header3'];

      for (const headerCmd of headerCommands) {
        expect(registry.findSlashCommand(headerCmd)).toBeDefined();
      }
    });

    it('should maintain all functionality from old ViewerRegistry', () => {
      registerCorePlugins(registry);

      // Architecture changed: text, task now use BaseNodeViewer (default)
      // date and task have custom viewers (TaskNodeViewer)
      const customViewerTypes = ['date', 'task'];

      for (const viewerType of customViewerTypes) {
        expect(registry.hasViewer(viewerType)).toBe(true);
      }

      // These types use BaseNodeViewer fallback (no custom viewer registered)
      const baseViewerTypes = ['text'];
      for (const viewerType of baseViewerTypes) {
        expect(registry.hasViewer(viewerType)).toBe(false);
      }
    });

    it('should register a reference component for each core node type', () => {
      registerCorePlugins(registry);

      // Verify currently implemented reference types have references
      const expectedReferenceTypes = [
        'text',
        'task',
        'date',
        'header',
        'code-block',
        'quote-block',
        'ordered-list'
      ];

      for (const referenceType of expectedReferenceTypes) {
        expect(registry.hasReferenceComponent(referenceType)).toBe(true);
      }
    });
  });
  // base-node-viewer's Backspace handlers (handleCombineWithPrevious,
  // handleDeleteNode) refuse to merge a node into the node above it when
  // pluginRegistry.acceptsContentMerge(previous node type) is false.
  describe('Content merge guard', () => {
    it.each(['code-block', 'quote-block', 'ordered-list', 'horizontal-line', 'table'])(
      'text below a %s does not merge into it',
      (structuredType) => {
        registerCorePlugins(registry);

        expect(registry.acceptsContentMerge(structuredType)).toBe(false);
        // A text node above still accepts the merge.
        expect(registry.acceptsContentMerge('text')).toBe(true);
      }
    );
  });

  // Enter on a revertible prefixed node must carry the prefix into the new sibling.
  // Without it, the sibling's first keystroke fails the pattern and canRevert turns
  // it back into text — the node type appears to "reset" on Enter.
  describe('Enter inherits the node prefix', () => {
    it('every plugin declaring prefixToInherit uses the prefix-inheritance strategy', () => {
      for (const plugin of corePlugins) {
        if (plugin.pattern?.prefixToInherit === undefined) continue;
        expect(
          plugin.pattern.splittingStrategy,
          `'${plugin.id}' declares prefixToInherit but would drop it on Enter`
        ).toBe('prefix-inheritance');
      }
    });

    it('splitting a checkbox at the end gives the new sibling an empty checkbox prefix', () => {
      registerCorePlugins(registry);
      const content = '- [x] Hey there';

      const result = patternSplitter.split(content, content.length);

      expect(result.beforeContent).toBe(content);
      expect(result.afterContent).toBe('- [ ] ');
      expect(result.newNodeCursorPosition).toBe(6);
    });

    it('Enter on an empty checkbox creates another empty checkbox', () => {
      registerCorePlugins(registry);

      const result = patternSplitter.split('- [ ] ', 6);

      expect(result.beforeContent).toBe('- [ ] ');
      expect(result.afterContent).toBe('- [ ] ');
    });
  });
});
