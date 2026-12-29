import { describe, it, expect } from 'vitest';
import {
  isAiChatAcpNode,
  isAiChatNode,
  isAiChatMessageNode,
  isAiChatNativeNode,
  isAiChatPtyNode,
  nodeToAiChatAcpNode,
  nodeToAiChatMessageNode,
  nodeToAiChatNativeNode,
  nodeToAiChatPtyNode
} from '$lib/types/ai-chat-node';
import { buildNode } from '../helpers/builders';

describe('chat node guards', () => {
  it('isAiChatNode is true for both subtypes and false for anything else', () => {
    expect(
      isAiChatNode(
        buildNode({
          id: 'n1',
          content: 'hello',
          nodeType: 'ai-chat-native'
        })
      )
    ).toBe(true);
    expect(
      isAiChatNode(
        buildNode({
          id: 'n1',
          content: 'hello',
          nodeType: 'ai-chat-pty'
        })
      )
    ).toBe(true);
    expect(
      isAiChatNode(
        buildNode({
          id: 'n1',
          content: 'hello'
        })
      )
    ).toBe(false);
    expect(
      isAiChatNode(
        buildNode({
          id: 'n1',
          content: 'hello',
          nodeType: 'task'
        })
      )
    ).toBe(false);
  });

  it('the subtype guards are false for the abstract base, which no node ever is', () => {
    expect(
      isAiChatNativeNode(
        buildNode({
          id: 'n1',
          content: 'hello',
          nodeType: 'ai-chat'
        })
      )
    ).toBe(false);
    expect(
      isAiChatPtyNode(
        buildNode({
          id: 'n1',
          content: 'hello',
          nodeType: 'ai-chat'
        })
      )
    ).toBe(false);
  });

  it('the subtype guards each match only their own type', () => {
    const native = buildNode({
      id: 'n1',
      content: 'hello',
      nodeType: 'ai-chat-native'
    });
    const pty = buildNode({
      id: 'n1',
      content: 'hello',
      nodeType: 'ai-chat-pty'
    });
    expect(isAiChatNativeNode(native)).toBe(true);
    expect(isAiChatNativeNode(pty)).toBe(false);
    expect(isAiChatPtyNode(pty)).toBe(true);
    expect(isAiChatPtyNode(native)).toBe(false);
  });
});

describe('chat message node', () => {
  it('isAiChatMessageNode matches only the message type', () => {
    expect(
      isAiChatMessageNode(
        buildNode({
          id: 'n1',
          content: 'hello',
          nodeType: 'ai-chat-message'
        })
      )
    ).toBe(true);
    expect(
      isAiChatMessageNode(
        buildNode({
          id: 'n1',
          content: 'hello',
          nodeType: 'ai-chat-native'
        })
      )
    ).toBe(false);
    expect(
      isAiChatMessageNode(
        buildNode({
          id: 'n1',
          content: 'hello'
        })
      )
    ).toBe(false);
  });

  it('nodeToAiChatMessageNode fills the role default and leaves optional fields unset', () => {
    const message = nodeToAiChatMessageNode(
      buildNode({
        id: 'm1',
        nodeType: 'ai-chat-message',
        content: 'hi there'
      })
    );
    expect(message.id).toBe('m1');
    expect(message.content).toBe('hi there');
    expect(message.role).toBe('user');
    expect(message.timestamp).toBeUndefined();
    expect(message.reasoning).toBeUndefined();
    expect(message.outcome).toBeUndefined();
    expect(message.options).toBeUndefined();
  });

  it('nodeToAiChatMessageNode carries the declared fields when present', () => {
    const message = nodeToAiChatMessageNode(
      buildNode({
        id: 'n1',
        content: 'hello',
        nodeType: 'ai-chat-message',
        role: 'assistant',
        timestamp: '2026-01-01T00:00:05Z',
        reasoning: 'thinking',
        outcome: 'clarified',
        options: ['a', 'b']
      })
    );
    expect(message).toMatchObject({
      role: 'assistant',
      timestamp: '2026-01-01T00:00:05Z',
      reasoning: 'thinking',
      outcome: 'clarified',
      options: ['a', 'b']
    });
  });

  it('nodeToAiChatMessageNode carries the ACP part and tool fields', () => {
    const message = nodeToAiChatMessageNode(
      buildNode({
        id: 'n1',
        content: 'hello',
        nodeType: 'ai-chat-message',
        role: 'assistant',
        partKind: 'tool_call',
        toolCallId: 'call_1',
        toolTitle: 'Read main.rs',
        toolKind: 'read',
        toolStatus: 'in_progress'
      })
    );
    expect(message.partKind).toBe('tool_call');
    expect(message.toolCallId).toBe('call_1');
    expect(message.toolTitle).toBe('Read main.rs');
    expect(message.toolKind).toBe('read');
    expect(message.toolStatus).toBe('in_progress');
  });

  it('nodeToAiChatMessageNode carries the confirmation fields', () => {
    const message = nodeToAiChatMessageNode(
      buildNode({
        id: 'n1',
        content: 'hello',
        nodeType: 'ai-chat-message',
        role: 'assistant',
        partKind: 'confirmation',
        confirmationId: 'req-1',
        confirmationDigest: 'd'.repeat(64),
        confirmationStatus: 'pending',
        confirmationArguments: '{"q":"x"}',
        confirmationCredentials: ['T from keychain:t']
      })
    );
    expect(message.partKind).toBe('confirmation');
    expect(message.confirmationId).toBe('req-1');
    expect(message.confirmationDigest).toBe('d'.repeat(64));
    expect(message.confirmationStatus).toBe('pending');
    expect(message.confirmationArguments).toBe('{"q":"x"}');
    expect(message.confirmationCredentials).toEqual(['T from keychain:t']);
    const plain = nodeToAiChatMessageNode(
      buildNode({
        id: 'n1',
        content: 'hello',
        nodeType: 'ai-chat-message'
      })
    );
    expect(plain.confirmationCredentials).toBeUndefined();
  });

  it('nodeToAiChatMessageNode leaves the part and tool fields unset on a native message', () => {
    const message = nodeToAiChatMessageNode(
      buildNode({
        id: 'n1',
        content: 'hello',
        nodeType: 'ai-chat-message'
      })
    );
    for (const key of ['partKind', 'toolCallId', 'toolTitle', 'toolKind', 'toolStatus'] as const) {
      expect(message[key]).toBeUndefined();
    }
  });

  it('nodeToAiChatMessageNode drops an options value that is not an array', () => {
    expect(
      nodeToAiChatMessageNode(
        buildNode({
          id: 'n1',
          content: 'hello',
          nodeType: 'ai-chat-message',
          options: 'a'
        })
      ).options
    ).toBeUndefined();
  });
});

describe('nodeToAiChatNativeNode', () => {
  it('passes through id, content, version, createdAt, modifiedAt verbatim', () => {
    const chat = nodeToAiChatNativeNode(
      buildNode({
        id: 'chat-1',
        content: 'some content',
        version: 7,
        modifiedAt: '2026-01-02T00:00:00Z',
        nodeType: 'ai-chat-native'
      })
    );

    expect(chat.id).toBe('chat-1');
    expect(chat.content).toBe('some content');
    expect(chat.version).toBe(7);
    expect(chat.createdAt).toBe('2026-01-01T00:00:00Z');
    expect(chat.modifiedAt).toBe('2026-01-02T00:00:00Z');
    expect(chat.nodeType).toBe('ai-chat-native');
  });

  it('fills the schema defaults when the wire shape omits a field', () => {
    const chat = nodeToAiChatNativeNode(
      buildNode({
        id: 'n1',
        content: 'hello'
      })
    );
    expect(chat.agent).toBe('');
    expect(chat.provider).toBe('native');
    expect(chat.turnStatus).toBe('idle');
    expect(chat.contextTokens).toBe(0);
  });

  it("carries no messages field: a chat's messages are its child nodes", () => {
    const chat = nodeToAiChatNativeNode(
      buildNode({
        id: 'n1',
        content: 'hello',
        messages: [{ role: 'user', content: 'hi' }]
      })
    );
    expect('messages' in chat).toBe(false);
  });

  it('carries through the declared fields when present', () => {
    const chat = nodeToAiChatNativeNode(
      buildNode({
        id: 'n1',
        content: 'hello',
        lifecycleStatus: 'archived',
        agent: 'nodespace',
        provider: 'openai-compat',
        model: 'gpt-4o',
        turnStatus: 'processing',
        contextTokens: 120,
        summary: 'about gpt',
        lastActive: '2026-01-03T00:00:00Z'
      })
    );
    expect(chat.lifecycleStatus).toBe('archived');
    expect(chat.agent).toBe('nodespace');
    expect(chat.provider).toBe('openai-compat');
    expect(chat.model).toBe('gpt-4o');
    expect(chat.turnStatus).toBe('processing');
    expect(chat.contextTokens).toBe(120);
    expect(chat.summary).toBe('about gpt');
    expect(chat.lastActive).toBe('2026-01-03T00:00:00Z');
  });

  it('leaves the optional fields undefined when absent', () => {
    const chat = nodeToAiChatNativeNode(
      // The builder defaults lifecycleStatus to active; this case needs it absent.
      buildNode({
        id: 'n1',
        content: 'hello',
        lifecycleStatus: undefined
      })
    );
    expect(chat.lifecycleStatus).toBeUndefined();
    expect(chat.model).toBeUndefined();
    expect(chat.summary).toBeUndefined();
    expect(chat.lastActive).toBeUndefined();
  });
});

describe('nodeToAiChatPtyNode', () => {
  it('reads the typed session fields', () => {
    const chat = nodeToAiChatPtyNode(
      buildNode({
        id: 'n1',
        content: 'hello',
        nodeType: 'ai-chat-pty',
        agent: 'claude-code',
        sessionStatus: 'ended',
        sessionId: 's-1',
        transcript: 'hi',
        summary: 'did a thing',
        exitCode: 0
      })
    );
    expect(chat.nodeType).toBe('ai-chat-pty');
    expect(chat.agent).toBe('claude-code');
    expect(chat.sessionStatus).toBe('ended');
    expect(chat.sessionId).toBe('s-1');
    expect(chat.transcript).toBe('hi');
    expect(chat.summary).toBe('did a thing');
    expect(chat.exitCode).toBe(0);
  });

  it('defaults sessionStatus to "active" and leaves unset session fields undefined', () => {
    const chat = nodeToAiChatPtyNode(
      buildNode({
        id: 'n1',
        content: 'hello'
      })
    );
    expect(chat.sessionStatus).toBe('active');
    expect(chat.sessionId).toBeUndefined();
    expect(chat.transcript).toBeUndefined();
    expect(chat.exitCode).toBeUndefined();
  });

  it('carries no native fields', () => {
    const chat = nodeToAiChatPtyNode(
      buildNode({
        id: 'n1',
        content: 'hello',
        messages: [{ role: 'user', content: 'x' }]
      })
    );
    expect('messages' in chat).toBe(false);
    expect('turnStatus' in chat).toBe(false);
  });
});

describe('nodeToAiChatAcpNode', () => {
  it('reads the typed session fields', () => {
    const chat = nodeToAiChatAcpNode(
      buildNode({
        id: 'n1',
        content: 'hello',
        nodeType: 'ai-chat-acp',
        agent: 'opencode',
        sessionStatus: 'ended',
        sessionId: 's-1',
        summary: 'did a thing'
      })
    );
    expect(chat.nodeType).toBe('ai-chat-acp');
    expect(chat.agent).toBe('opencode');
    expect(chat.sessionStatus).toBe('ended');
    expect(chat.sessionId).toBe('s-1');
    expect(chat.summary).toBe('did a thing');
    expect(isAiChatAcpNode(chat)).toBe(true);
    expect(isAiChatNode(chat)).toBe(true);
    expect(isAiChatPtyNode(chat)).toBe(false);
  });

  it('defaults sessionStatus to "active" and carries no terminal or native fields', () => {
    const chat = nodeToAiChatAcpNode(
      buildNode({
        id: 'n1',
        content: 'hello',
        transcript: 'x',
        turnStatus: 'idle'
      })
    );
    expect(chat.sessionStatus).toBe('active');
    expect(chat.sessionId).toBeUndefined();
    expect('transcript' in chat).toBe(false);
    expect('exitCode' in chat).toBe(false);
    expect('turnStatus' in chat).toBe(false);
  });
});
