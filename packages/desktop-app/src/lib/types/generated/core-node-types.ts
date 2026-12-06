// Generated from `packages/nodespace-types` by `bun run gen:types`. Do not edit.
import type { CoreTypeEntry } from './core-type-entry';

/** Every core type, in registry order. */
export const CORE_NODE_TYPES = [
  {
    id: 'text',
    parent: null,
    abstract: false,
    category: 'primitive',
    mentionable: true,
    excludedFromDefaultQueries: false,
    typedUpdate: false,
    structure: { children: { rule: 'any' }, parent: { rule: 'any' } }
  },
  {
    id: 'header',
    parent: null,
    abstract: false,
    category: 'primitive',
    mentionable: true,
    excludedFromDefaultQueries: false,
    typedUpdate: false,
    structure: { children: { rule: 'any' }, parent: { rule: 'any' } }
  },
  {
    id: 'code-block',
    parent: null,
    abstract: false,
    category: 'primitive',
    mentionable: true,
    excludedFromDefaultQueries: false,
    typedUpdate: false,
    structure: { children: { rule: 'none' }, parent: { rule: 'any' } }
  },
  {
    id: 'quote-block',
    parent: null,
    abstract: false,
    category: 'primitive',
    mentionable: true,
    excludedFromDefaultQueries: false,
    typedUpdate: false,
    structure: { children: { rule: 'any' }, parent: { rule: 'any' } }
  },
  {
    id: 'ordered-list',
    parent: null,
    abstract: false,
    category: 'primitive',
    mentionable: true,
    excludedFromDefaultQueries: false,
    typedUpdate: false,
    structure: { children: { rule: 'none' }, parent: { rule: 'any' } }
  },
  {
    id: 'checkbox',
    parent: null,
    abstract: false,
    category: 'primitive',
    mentionable: true,
    excludedFromDefaultQueries: false,
    typedUpdate: false,
    structure: { children: { rule: 'any' }, parent: { rule: 'any' } }
  },
  {
    id: 'horizontal-line',
    parent: null,
    abstract: false,
    category: 'primitive',
    mentionable: true,
    excludedFromDefaultQueries: false,
    typedUpdate: false,
    structure: { children: { rule: 'none' }, parent: { rule: 'any' } }
  },
  {
    id: 'table',
    parent: null,
    abstract: false,
    category: 'primitive',
    mentionable: true,
    excludedFromDefaultQueries: false,
    typedUpdate: false,
    structure: { children: { rule: 'none' }, parent: { rule: 'any' } }
  },
  {
    id: 'date',
    parent: null,
    abstract: false,
    category: 'primitive',
    mentionable: true,
    excludedFromDefaultQueries: false,
    typedUpdate: false,
    structure: { children: { rule: 'any' }, parent: { rule: 'must_be_root' } }
  },
  {
    id: 'agent-guidance',
    parent: null,
    abstract: false,
    category: 'primitive',
    mentionable: true,
    excludedFromDefaultQueries: false,
    typedUpdate: false,
    structure: { children: { rule: 'any' }, parent: { rule: 'any' } }
  },
  {
    id: 'task',
    parent: null,
    abstract: false,
    category: 'flat',
    mentionable: true,
    excludedFromDefaultQueries: false,
    typedUpdate: true,
    structure: { children: { rule: 'any' }, parent: { rule: 'any' } }
  },
  {
    id: 'issue',
    parent: 'task',
    abstract: false,
    category: 'flat',
    mentionable: true,
    excludedFromDefaultQueries: false,
    typedUpdate: true,
    structure: { children: { rule: 'any' }, parent: { rule: 'any' } }
  },
  {
    id: 'project',
    parent: null,
    abstract: false,
    category: 'flat',
    mentionable: true,
    excludedFromDefaultQueries: false,
    typedUpdate: true,
    structure: { children: { rule: 'any' }, parent: { rule: 'any' } }
  },
  {
    id: 'software-project',
    parent: 'project',
    abstract: false,
    category: 'flat',
    mentionable: true,
    excludedFromDefaultQueries: false,
    typedUpdate: true,
    structure: { children: { rule: 'any' }, parent: { rule: 'any' } }
  },
  {
    id: 'spec',
    parent: null,
    abstract: false,
    category: 'flat',
    mentionable: true,
    excludedFromDefaultQueries: false,
    typedUpdate: true,
    structure: { children: { rule: 'any' }, parent: { rule: 'any' } }
  },
  {
    id: 'decision',
    parent: null,
    abstract: false,
    category: 'flat',
    mentionable: true,
    excludedFromDefaultQueries: false,
    typedUpdate: true,
    structure: { children: { rule: 'any' }, parent: { rule: 'any' } }
  },
  {
    id: 'person',
    parent: null,
    abstract: false,
    category: 'flat',
    mentionable: true,
    excludedFromDefaultQueries: false,
    typedUpdate: true,
    structure: { children: { rule: 'any' }, parent: { rule: 'any' } }
  },
  {
    id: 'collection',
    parent: null,
    abstract: false,
    category: 'flat',
    mentionable: false,
    excludedFromDefaultQueries: false,
    typedUpdate: true,
    structure: { children: { rule: 'any' }, parent: { rule: 'must_be_root' } }
  },
  {
    id: 'skill',
    parent: null,
    abstract: false,
    category: 'flat',
    mentionable: true,
    excludedFromDefaultQueries: false,
    typedUpdate: true,
    structure: { children: { rule: 'any' }, parent: { rule: 'any' } }
  },
  {
    id: 'database-settings',
    parent: null,
    abstract: false,
    category: 'structured',
    mentionable: true,
    excludedFromDefaultQueries: false,
    typedUpdate: true,
    structure: { children: { rule: 'none' }, parent: { rule: 'any' } }
  },
  {
    id: 'query',
    parent: null,
    abstract: false,
    category: 'structured',
    mentionable: true,
    excludedFromDefaultQueries: false,
    typedUpdate: true,
    structure: { children: { rule: 'none' }, parent: { rule: 'any' } }
  },
  {
    id: 'schema',
    parent: null,
    abstract: false,
    category: 'structured',
    mentionable: false,
    excludedFromDefaultQueries: false,
    typedUpdate: false,
    structure: { children: { rule: 'any' }, parent: { rule: 'must_be_root' } }
  },
  {
    id: 'play',
    parent: null,
    abstract: false,
    category: 'structured',
    mentionable: true,
    excludedFromDefaultQueries: false,
    typedUpdate: true,
    structure: { children: { rule: 'any' }, parent: { rule: 'any' } }
  },
  {
    id: 'ai-chat',
    parent: null,
    abstract: true,
    category: 'flat',
    mentionable: false,
    excludedFromDefaultQueries: false,
    typedUpdate: false,
    structure: { children: { rule: 'any' }, parent: { rule: 'any' } }
  },
  {
    id: 'ai-chat-native',
    parent: 'ai-chat',
    abstract: false,
    category: 'flat',
    mentionable: false,
    excludedFromDefaultQueries: false,
    typedUpdate: false,
    structure: { children: { rule: 'any' }, parent: { rule: 'any' } }
  },
  {
    id: 'ai-chat-pty',
    parent: 'ai-chat',
    abstract: false,
    category: 'flat',
    mentionable: false,
    excludedFromDefaultQueries: false,
    typedUpdate: false,
    structure: { children: { rule: 'any' }, parent: { rule: 'any' } }
  },
  {
    id: 'ai-chat-acp',
    parent: 'ai-chat',
    abstract: false,
    category: 'flat',
    mentionable: false,
    excludedFromDefaultQueries: false,
    typedUpdate: false,
    structure: { children: { rule: 'any' }, parent: { rule: 'any' } }
  },
  {
    id: 'ai-chat-message',
    parent: null,
    abstract: false,
    category: 'flat',
    mentionable: false,
    excludedFromDefaultQueries: true,
    typedUpdate: false,
    structure: {
      children: { rule: 'none' },
      parent: { rule: 'must_have_parent_of', types: ['ai-chat-acp', 'ai-chat-native'] }
    }
  },
  {
    id: 'comment',
    parent: null,
    abstract: false,
    category: 'primitive',
    mentionable: false,
    excludedFromDefaultQueries: true,
    typedUpdate: false,
    structure: {
      children: { rule: 'any_except', types: ['comment'] },
      parent: { rule: 'must_be_root' }
    }
  },
  {
    id: 'comment-reply',
    parent: null,
    abstract: false,
    category: 'primitive',
    mentionable: false,
    excludedFromDefaultQueries: true,
    typedUpdate: false,
    structure: {
      children: { rule: 'none' },
      parent: { rule: 'must_have_parent_of', types: ['comment'] }
    }
  },
  {
    id: 'tool',
    parent: null,
    abstract: true,
    category: 'structured',
    mentionable: true,
    excludedFromDefaultQueries: false,
    typedUpdate: false,
    structure: { children: { rule: 'none' }, parent: { rule: 'any' } }
  },
  {
    id: 'tool-native',
    parent: 'tool',
    abstract: false,
    category: 'structured',
    mentionable: true,
    excludedFromDefaultQueries: false,
    typedUpdate: false,
    structure: { children: { rule: 'any' }, parent: { rule: 'any' } }
  },
  {
    id: 'tool-mcp',
    parent: 'tool',
    abstract: false,
    category: 'structured',
    mentionable: true,
    excludedFromDefaultQueries: false,
    typedUpdate: false,
    structure: { children: { rule: 'any' }, parent: { rule: 'any' } }
  },
  {
    id: 'tool-rest',
    parent: 'tool',
    abstract: false,
    category: 'structured',
    mentionable: true,
    excludedFromDefaultQueries: false,
    typedUpdate: false,
    structure: { children: { rule: 'any' }, parent: { rule: 'any' } }
  },
  {
    id: 'tool-cli',
    parent: 'tool',
    abstract: false,
    category: 'structured',
    mentionable: true,
    excludedFromDefaultQueries: false,
    typedUpdate: false,
    structure: { children: { rule: 'any' }, parent: { rule: 'any' } }
  }
] as const satisfies readonly CoreTypeEntry[];
