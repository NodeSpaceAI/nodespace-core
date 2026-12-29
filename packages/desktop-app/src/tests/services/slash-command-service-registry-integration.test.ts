/**
 * SlashCommandService over the plugin registry.
 *
 * The service holds no commands of its own: it lists, filters, finds and executes
 * whatever the plugin registry has registered. These tests register the core
 * plugins and check the exact commands and the exact text each one inserts, then
 * show that the service follows the registry when it changes.
 */

import { expect, describe, it, beforeEach, afterEach } from 'vitest';
import { SlashCommandService } from '../../lib/services/slash-command-service.js';
import { pluginRegistry } from '$lib/plugins/index';
import { registerCorePlugins } from '$lib/plugins/core-plugins';

describe('SlashCommandService over the plugin registry', () => {
  let service: SlashCommandService;

  beforeEach(() => {
    service = SlashCommandService.getInstance();
    pluginRegistry.clear();
    registerCorePlugins(pluginRegistry);
  });

  afterEach(() => {
    // Leave the registry as the setup file built it for the files that follow.
    pluginRegistry.clear();
    registerCorePlugins(pluginRegistry);
  });

  describe('listing', () => {
    it('lists exactly the core commands that have a slash command, ordered by id', () => {
      expect(service.getCommands().map((cmd) => cmd.id)).toEqual([
        'checkbox',
        'code',
        'header1',
        'header2',
        'header3',
        'hr',
        'ordered-list',
        'quote',
        'table',
        'task',
        'text'
      ]);
    });

    it('lists each command once', () => {
      const ids = service.getCommands().map((cmd) => cmd.id);

      expect(new Set(ids).size).toBe(ids.length);
    });

    it('maps each command to the node type and header level it creates', () => {
      const byId = Object.fromEntries(
        service.getCommands().map((cmd) => [cmd.id, [cmd.nodeType, cmd.headerLevel]])
      );

      expect(byId).toEqual({
        checkbox: ['checkbox', undefined],
        code: ['code-block', undefined],
        header1: ['header', 1],
        header2: ['header', 2],
        header3: ['header', 3],
        hr: ['horizontal-line', undefined],
        'ordered-list': ['ordered-list', undefined],
        quote: ['quote-block', undefined],
        table: ['table', undefined],
        task: ['task', undefined],
        text: ['text', 0]
      });
    });
  });

  describe('filtering and finding', () => {
    it('returns every command for an empty or blank query', () => {
      expect(service.filterCommands('')).toEqual(service.getCommands());
      expect(service.filterCommands('   ')).toEqual(service.getCommands());
    });

    it('matches the query against the name and the id, ignoring case', () => {
      expect(service.filterCommands('HEADER').map((cmd) => cmd.id)).toEqual([
        'header1',
        'header2',
        'header3'
      ]);
      expect(service.filterCommands('ordered-list').map((cmd) => cmd.id)).toEqual(['ordered-list']);
      expect(service.filterCommands('horizontal').map((cmd) => cmd.id)).toEqual(['hr']);
    });

    it('returns nothing for a query that matches no command', () => {
      expect(service.filterCommands('no-such-command')).toEqual([]);
    });

    it('finds a command by id and returns null for an unknown id', () => {
      expect(service.findCommand('task')).toMatchObject({ id: 'task', nodeType: 'task' });
      expect(service.findCommand('nope')).toBeNull();
    });
  });

  describe('executing', () => {
    it.each([
      ['text', { content: '', nodeType: 'text', headerLevel: 0 }],
      ['task', { content: '', nodeType: 'task' }],
      ['header1', { content: '# ', nodeType: 'header', headerLevel: 1 }],
      ['header2', { content: '## ', nodeType: 'header', headerLevel: 2 }],
      ['header3', { content: '### ', nodeType: 'header', headerLevel: 3 }],
      ['checkbox', { content: '- [ ] ', nodeType: 'checkbox', desiredCursorPosition: 6 }],
      ['quote', { content: '> ', nodeType: 'quote-block', desiredCursorPosition: 2 }],
      ['ordered-list', { content: '1. ', nodeType: 'ordered-list', desiredCursorPosition: 3 }],
      ['code', { content: '```\n\n```', nodeType: 'code-block', desiredCursorPosition: 4 }],
      ['hr', { content: '---', nodeType: 'horizontal-line' }],
      [
        'table',
        {
          content: '| Column 1 | Column 2 |\n| --- | --- |\n| | |',
          nodeType: 'table',
          desiredCursorPosition: 2
        }
      ]
    ])('inserts the right content and node type for %s', (id, expected) => {
      const result = service.executeCommand(service.findCommand(id)!);

      expect(result).toMatchObject(expected);
    });

    it('falls back to an empty text node for a command the registry no longer knows', () => {
      const command = service.findCommand('task')!;
      pluginRegistry.clear();

      expect(service.executeCommand(command)).toEqual({
        content: '',
        nodeType: 'text',
        headerLevel: 0
      });
    });
  });

  describe('following the registry', () => {
    it('lists no commands once the registry is cleared', () => {
      pluginRegistry.clear();

      expect(service.getCommands()).toEqual([]);
      expect(service.findCommand('task')).toBeNull();
    });
  });
});
