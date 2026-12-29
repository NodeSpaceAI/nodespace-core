/**
 * ChatInput: renders the real component and drives its textarea and send button.
 * Enter sends the trimmed text and clears the box, Shift+Enter leaves the line break
 * alone, Escape clears, and nothing is sent when the box is blank or disabled.
 */
/* global HTMLButtonElement */
import { describe, it, expect, vi, afterEach } from 'vitest';
import { render, cleanup, fireEvent } from '@testing-library/svelte';

vi.mock('$lib/utils/logger', () => ({
  createLogger: () => ({ debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() })
}));

import ChatInput from '$lib/components/chat/chat-input.svelte';

function mount(props: { disabled?: boolean } = {}) {
  const onSend = vi.fn();
  const result = render(ChatInput, { props: { onSend, ...props } });
  const textarea = result.getByLabelText('Chat message input') as HTMLTextAreaElement;
  const sendButton = result.getByLabelText('Send message') as HTMLButtonElement;
  return { onSend, textarea, sendButton };
}

async function type(textarea: HTMLTextAreaElement, text: string): Promise<void> {
  await fireEvent.input(textarea, { target: { value: text } });
}

describe('ChatInput', () => {
  afterEach(() => cleanup());

  describe('Enter', () => {
    it('sends the trimmed text, clears the box and cancels the default newline', async () => {
      const { onSend, textarea } = mount();
      await type(textarea, '  hello world  ');

      const notCancelled = await fireEvent.keyDown(textarea, { key: 'Enter' });

      expect(onSend).toHaveBeenCalledTimes(1);
      expect(onSend).toHaveBeenCalledWith('hello world');
      expect(textarea.value).toBe('');
      expect(notCancelled).toBe(false);
    });

    it('Shift+Enter neither sends nor cancels the newline', async () => {
      const { onSend, textarea } = mount();
      await type(textarea, 'hello world');

      const notCancelled = await fireEvent.keyDown(textarea, { key: 'Enter', shiftKey: true });

      expect(onSend).not.toHaveBeenCalled();
      expect(notCancelled).toBe(true);
      expect(textarea.value).toBe('hello world');
    });

    it('does not send a blank box, and still cancels the newline', async () => {
      const { onSend, textarea } = mount();
      await type(textarea, '   ');

      const notCancelled = await fireEvent.keyDown(textarea, { key: 'Enter' });

      expect(onSend).not.toHaveBeenCalled();
      expect(notCancelled).toBe(false);
    });

    it('does not send while disabled', async () => {
      const { onSend, textarea } = mount({ disabled: true });
      textarea.value = 'hello';
      await fireEvent.input(textarea);

      await fireEvent.keyDown(textarea, { key: 'Enter' });

      expect(onSend).not.toHaveBeenCalled();
    });
  });

  describe('Escape', () => {
    it('clears what was typed', async () => {
      const { onSend, textarea, sendButton } = mount();
      await type(textarea, 'some text');
      expect(sendButton.disabled).toBe(false);

      await fireEvent.keyDown(textarea, { key: 'Escape' });

      expect(textarea.value).toBe('');
      expect(sendButton.disabled).toBe(true);
      expect(onSend).not.toHaveBeenCalled();
    });
  });

  describe('send button', () => {
    it('is enabled only when there is text to send and the input is enabled', async () => {
      const { textarea, sendButton } = mount();
      expect(sendButton.disabled).toBe(true);

      await type(textarea, '   ');
      expect(sendButton.disabled).toBe(true);

      await type(textarea, 'hello');
      expect(sendButton.disabled).toBe(false);
    });

    it('is disabled when the input is disabled, even with text', async () => {
      const { textarea, sendButton } = mount({ disabled: true });
      textarea.value = 'hello';
      await fireEvent.input(textarea);

      expect(sendButton.disabled).toBe(true);
    });

    it('sends the trimmed text when clicked', async () => {
      const { onSend, textarea, sendButton } = mount();
      await type(textarea, ' hi ');

      await fireEvent.click(sendButton);

      expect(onSend).toHaveBeenCalledWith('hi');
      expect(textarea.value).toBe('');
    });
  });
});
