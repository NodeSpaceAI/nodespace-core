/**
 * Unit tests for the logger utility.
 *
 * Every test observes real output: which console method is called with which
 * arguments for an enabled logger, what a disabled logger stays silent about, and
 * what is forwarded to the debug channel. The debug channel is the only module
 * replaced, so the forwarding can be seen.
 */
import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';

const { channelWrite, channelEnabled } = vi.hoisted(() => ({
  channelWrite: vi.fn(),
  channelEnabled: vi.fn()
}));

vi.mock('$lib/services/debug-channel', () => ({
  debugChannelWrite: channelWrite,
  isChannelEnabledSync: channelEnabled
}));

// The setup files already load the real logger, so it is imported again after a
// module reset to pick up the replaced debug channel.
vi.resetModules();
const { Logger, createLogger, logger } = await import('$lib/utils/logger');

describe('logger utility', () => {
  let consoleDebugSpy: ReturnType<typeof vi.spyOn>;
  let consoleLogSpy: ReturnType<typeof vi.spyOn>;
  let consoleWarnSpy: ReturnType<typeof vi.spyOn>;
  let consoleErrorSpy: ReturnType<typeof vi.spyOn>;
  let consoleGroupSpy: ReturnType<typeof vi.spyOn>;
  let consoleGroupEndSpy: ReturnType<typeof vi.spyOn>;

  beforeEach(() => {
    consoleDebugSpy = vi.spyOn(console, 'debug').mockImplementation(() => {});
    consoleLogSpy = vi.spyOn(console, 'log').mockImplementation(() => {});
    consoleWarnSpy = vi.spyOn(console, 'warn').mockImplementation(() => {});
    consoleErrorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    consoleGroupSpy = vi.spyOn(console, 'group').mockImplementation(() => {});
    consoleGroupEndSpy = vi.spyOn(console, 'groupEnd').mockImplementation(() => {});
    channelWrite.mockReset();
    channelEnabled.mockReset();
    channelEnabled.mockReturnValue(false);
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  function expectNoConsoleOutput(): void {
    expect(consoleDebugSpy).not.toHaveBeenCalled();
    expect(consoleLogSpy).not.toHaveBeenCalled();
    expect(consoleWarnSpy).not.toHaveBeenCalled();
    expect(consoleErrorSpy).not.toHaveBeenCalled();
    expect(consoleGroupSpy).not.toHaveBeenCalled();
    expect(consoleGroupEndSpy).not.toHaveBeenCalled();
  }

  describe('default state under test', () => {
    it('keeps a logger made by createLogger silent at every level', () => {
      const log = createLogger('TestService');
      log.debug('message', { data: 1 });
      log.info('message');
      log.warn('message');
      log.error('message');
      log.group('Group');
      log.groupEnd();
      log.time('Operation')();

      expectNoConsoleOutput();
    });

    it('keeps the default logger silent', () => {
      logger.error('message');
      logger.warn('message');

      expectNoConsoleOutput();
    });

    it('does not forward anything from a disabled logger to the debug channel', () => {
      const log = createLogger('TestService');
      log.error('message');

      expect(channelWrite).not.toHaveBeenCalled();
    });

    it('returns a callable no-op from time() so callers can always call it', () => {
      const done = createLogger('TestService').time('Operation');

      expect(done).toBeTypeOf('function');
      expect(done()).toBeUndefined();
      expectNoConsoleOutput();
    });
  });

  describe('createLogger', () => {
    it('gives each logger its own prefix', () => {
      const first = new Logger({ enabled: true, level: 'debug', prefix: 'First' });
      const second = new Logger({ enabled: true, level: 'debug', prefix: 'Second' });

      first.info('a');
      second.info('b');

      expect(consoleLogSpy.mock.calls).toEqual([['[First] a'], ['[Second] b']]);
    });
  });

  describe('console output of an enabled logger', () => {
    it.each([
      ['debug', () => consoleDebugSpy],
      ['info', () => consoleLogSpy],
      ['warn', () => consoleWarnSpy],
      ['error', () => consoleErrorSpy]
    ] as const)('sends %s messages to the matching console method only', (level, spyOf) => {
      const log = new Logger({ enabled: true, level: 'debug', prefix: '' });

      log[level]('hello');

      expect(spyOf()).toHaveBeenCalledTimes(1);
      expect(spyOf()).toHaveBeenCalledWith('hello');
      const others = [consoleDebugSpy, consoleLogSpy, consoleWarnSpy, consoleErrorSpy].filter(
        (spy) => spy !== spyOf()
      );
      for (const spy of others) {
        expect(spy).not.toHaveBeenCalled();
      }
    });

    it.each(['debug', 'info', 'warn', 'error'] as const)(
      'prefixes %s messages with the logger name in square brackets',
      (level) => {
        const log = new Logger({ enabled: true, level: 'debug', prefix: 'MyService' });
        log[level]('hello');

        const spy = {
          debug: consoleDebugSpy,
          info: consoleLogSpy,
          warn: consoleWarnSpy,
          error: consoleErrorSpy
        }[level];
        expect(spy).toHaveBeenCalledWith('[MyService] hello');
      }
    );

    it('adds no prefix when the prefix is empty', () => {
      new Logger({ enabled: true, level: 'debug', prefix: '' }).info('hello');
      new Logger({ enabled: true, level: 'debug' }).info('hello');

      expect(consoleLogSpy.mock.calls).toEqual([['hello'], ['hello']]);
    });

    it('passes the data argument through as the second console argument', () => {
      const log = new Logger({ enabled: true, level: 'debug', prefix: 'S' });
      const data = { key: 'value', nested: { n: 1 } };
      const err = new Error('boom');

      log.debug('d', data);
      log.info('i', data);
      log.warn('w', 42);
      log.error('e', err);

      expect(consoleDebugSpy).toHaveBeenCalledWith('[S] d', data);
      expect(consoleLogSpy).toHaveBeenCalledWith('[S] i', data);
      expect(consoleWarnSpy).toHaveBeenCalledWith('[S] w', 42);
      expect(consoleErrorSpy).toHaveBeenCalledWith('[S] e', err);
      expect(consoleErrorSpy.mock.calls[0][1]).toBe(err);
    });

    it.each([
      ['zero', 0],
      ['false', false],
      ['an empty string', ''],
      ['null', null]
    ])('passes %s through as data because only undefined means no data', (_name, value) => {
      const log = new Logger({ enabled: true, level: 'debug', prefix: '' });

      log.info('message', value);

      expect(consoleLogSpy).toHaveBeenCalledTimes(1);
      expect(consoleLogSpy.mock.calls[0]).toHaveLength(2);
      expect(consoleLogSpy.mock.calls[0][1]).toBe(value);
    });

    it('passes one argument, not two, when the data is undefined', () => {
      const log = new Logger({ enabled: true, level: 'debug', prefix: '' });

      log.debug('a', undefined);
      log.info('b', undefined);
      log.warn('c', undefined);
      log.error('d', undefined);

      for (const spy of [consoleDebugSpy, consoleLogSpy, consoleWarnSpy, consoleErrorSpy]) {
        expect(spy.mock.calls[0]).toHaveLength(1);
      }
    });

    it('passes a circular object to the console untouched instead of serialising it', () => {
      const log = new Logger({ enabled: true, level: 'debug', prefix: '' });
      const circular: { self?: unknown } = {};
      circular.self = circular;

      log.error('circular', circular);

      expect(consoleErrorSpy.mock.calls[0][1]).toBe(circular);
    });

    it('does not log anything when enabled is false even at debug level', () => {
      const log = new Logger({ enabled: false, level: 'debug', prefix: 'Off' });

      log.debug('a');
      log.error('b');
      log.group('c');
      log.time('d')();

      expectNoConsoleOutput();
    });
  });

  describe('level filtering', () => {
    it.each([
      ['debug', ['debug', 'info', 'warn', 'error']],
      ['info', ['info', 'warn', 'error']],
      ['warn', ['warn', 'error']],
      ['error', ['error']]
    ] as const)('at level %s shows exactly %j', (level, shown) => {
      const log = new Logger({ enabled: true, level, prefix: '' });
      const spies = {
        debug: consoleDebugSpy,
        info: consoleLogSpy,
        warn: consoleWarnSpy,
        error: consoleErrorSpy
      };

      for (const name of ['debug', 'info', 'warn', 'error'] as const) {
        log[name](`${name} message`);
      }

      for (const name of ['debug', 'info', 'warn', 'error'] as const) {
        if ((shown as readonly string[]).includes(name)) {
          expect(spies[name]).toHaveBeenCalledWith(`${name} message`);
        } else {
          expect(spies[name]).not.toHaveBeenCalled();
        }
      }
    });
  });

  describe('group and time', () => {
    it('opens and closes a console group at debug level, prefixing the label', () => {
      const log = new Logger({ enabled: true, level: 'debug', prefix: 'GroupService' });

      log.group('Test Group');
      log.groupEnd();

      expect(consoleGroupSpy).toHaveBeenCalledWith('[GroupService] Test Group');
      expect(consoleGroupEndSpy).toHaveBeenCalledTimes(1);
    });

    it('does not group above debug level', () => {
      const log = new Logger({ enabled: true, level: 'warn', prefix: '' });

      log.group('Test Group');
      log.groupEnd();

      expect(consoleGroupSpy).not.toHaveBeenCalled();
      expect(consoleGroupEndSpy).not.toHaveBeenCalled();
    });

    it('logs the elapsed milliseconds with two decimals only when the returned function is called', () => {
      const now = vi.spyOn(performance, 'now');
      now.mockReturnValueOnce(1000).mockReturnValueOnce(1123.456);
      const log = new Logger({ enabled: true, level: 'debug', prefix: 'Timing' });

      const done = log.time('Load data');
      expect(consoleDebugSpy).not.toHaveBeenCalled();
      done();

      expect(consoleDebugSpy).toHaveBeenCalledTimes(1);
      expect(consoleDebugSpy).toHaveBeenCalledWith('[Timing] Load data: 123.46ms');
    });

    it('times several operations independently', () => {
      const now = vi.spyOn(performance, 'now');
      now
        .mockReturnValueOnce(0) // start a
        .mockReturnValueOnce(10) // start b
        .mockReturnValueOnce(30) // end b
        .mockReturnValueOnce(100); // end a
      const log = new Logger({ enabled: true, level: 'debug', prefix: '' });

      const doneA = log.time('a');
      const doneB = log.time('b');
      doneB();
      doneA();

      expect(consoleDebugSpy.mock.calls).toEqual([['b: 20.00ms'], ['a: 100.00ms']]);
    });

    it('returns a no-op from time() above debug level', () => {
      const log = new Logger({ enabled: true, level: 'info', prefix: '' });

      log.time('Operation')();

      expect(consoleDebugSpy).not.toHaveBeenCalled();
    });
  });

  describe('debug channel', () => {
    it('forwards each logged message to the channel with its level, prefixed message and data', () => {
      const log = new Logger({ enabled: true, level: 'debug', prefix: 'Fwd' });
      const data = { id: 7 };

      log.warn('careful', data);

      const events = channelWrite.mock.calls.map((c) => c[0]);
      expect(events).toHaveLength(1);
      expect(events[0]).toMatchObject({
        kind: 'console',
        level: 'warn',
        message: '[Fwd] careful',
        data
      });
      expect(typeof events[0].timestamp).toBe('string');
    });

    it('forwards nothing for a message the level filter drops', () => {
      const log = new Logger({ enabled: true, level: 'error', prefix: '' });

      log.debug('hidden');

      expect(channelWrite).not.toHaveBeenCalled();
    });

    it('shows every level while the channel is enabled, even at error level', () => {
      channelEnabled.mockReturnValue(true);
      const log = new Logger({ enabled: true, level: 'error', prefix: '' });

      log.debug('d');
      log.info('i');

      expect(consoleDebugSpy).toHaveBeenCalledWith('d');
      expect(consoleLogSpy).toHaveBeenCalledWith('i');
      expect(channelWrite.mock.calls.map((c) => c[0].level)).toEqual(['debug', 'info']);
    });

    it('stays silent while the channel is enabled if the logger itself is disabled', () => {
      channelEnabled.mockReturnValue(true);
      const log = new Logger({ enabled: false, level: 'debug', prefix: '' });

      log.error('e');

      expectNoConsoleOutput();
      expect(channelWrite).not.toHaveBeenCalled();
    });
  });
});
