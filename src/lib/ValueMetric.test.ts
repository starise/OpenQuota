import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import ValueMetric from './ValueMetric.svelte';

const mocks = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock('@tauri-apps/api/core', () => ({ invoke: mocks.invoke }));

describe('ValueMetric', () => {
  beforeEach(() => {
    mocks.invoke.mockReset();
  });
  afterEach(cleanup);
  it('renders combined credit values with an exact tooltip for large balances', () => {
    render(ValueMetric, {
      providerId: 'codex',
      label: 'Extra Usage',
      metric: {
        id: 'credits',
        label: 'Extra Usage',
        values: [
          { number: 1200, kind: 'dollars', estimated: false },
          { number: 30000, kind: 'count', label: 'credits', estimated: false },
        ],
        expiriesAt: [],
      },
      now: Date.parse('2026-02-20T16:00:00Z'),
      resetDisplay: 'countdown',
      timeFormat: 'twentyFourHour',
    });

    expect(screen.getByText('$1.2K · 30K credits')).toHaveAttribute(
      'data-tooltip',
      '$1,200.00 · 30,000 credits',
    );
  });

  it('renders provider amounts in their reported currency', () => {
    render(ValueMetric, {
      providerId: 'claude',
      label: 'Extra Usage',
      metric: {
        id: 'extra',
        label: 'Extra Usage',
        values: [
          { number: 12.5, kind: 'dollars', label: 'spent', estimated: false, currency: 'EUR' },
        ],
        expiriesAt: [],
      },
      now: Date.parse('2026-02-20T16:00:00Z'),
      resetDisplay: 'countdown',
      timeFormat: 'twentyFourHour',
    });

    expect(screen.getByText('€12.50 spent')).toBeInTheDocument();
  });

  it('marks only value rows that contain an estimated value', () => {
    render(ValueMetric, {
      providerId: 'codex',
      label: 'Extra Usage',
      metric: {
        id: 'credits',
        label: 'Extra Usage',
        values: [
          { number: 4, kind: 'dollars', estimated: true },
          { number: 100, kind: 'count', label: 'credits', estimated: false },
        ],
        expiriesAt: [],
      },
      now: Date.parse('2026-02-20T16:00:00Z'),
      resetDisplay: 'countdown',
      timeFormat: 'twentyFourHour',
    });

    expect(screen.getByLabelText('Estimated value')).toHaveAttribute(
      'data-tooltip',
      'Estimated locally, so it may differ from billed usage.',
    );
  });

  it('opens a sorted reset-expiry timeline and distinguishes count-only fallback', async () => {
    const { rerender } = render(ValueMetric, {
      providerId: 'codex',
      label: 'Rate Limit Resets',
      metric: {
        id: 'rateLimitResets',
        label: 'Rate Limit Resets',
        values: [{ number: 2, kind: 'count', label: 'available', estimated: false }],
        expiriesAt: ['2026-02-20T19:00:00Z', '2026-02-20T17:30:00Z'],
      },
      now: Date.parse('2026-02-20T16:00:00Z'),
      resetDisplay: 'countdown',
      timeFormat: 'twentyFourHour',
    });

    const trigger = screen.getByRole('button', { name: 'Rate Limit Resets: 2 available' });
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
    await fireEvent.click(trigger);
    expect(screen.getByRole('dialog', { name: 'Rate Limit Resets details' })).toBeVisible();
    expect(screen.getByText('1h 30m')).toBeInTheDocument();
    expect(screen.getByText('3h')).toBeInTheDocument();

    rerender({
      label: 'Rate Limit Resets',
      metric: {
        id: 'rateLimitResets',
        label: 'Rate Limit Resets',
        values: [{ number: 3, kind: 'count', label: 'available', estimated: false }],
        expiriesAt: [],
      },
      now: Date.parse('2026-02-20T16:00:00Z'),
      resetDisplay: 'countdown',
      timeFormat: 'twentyFourHour',
    });
    expect(screen.getAllByText('3 available')).toHaveLength(2);
    expect(screen.getByText('Expiry times unavailable')).toBeInTheDocument();
  });

  it('requires confirmation and claims one explicitly selected reset credit', async () => {
    mocks.invoke.mockResolvedValue('success');
    render(ValueMetric, {
      providerId: 'codex',
      label: 'Rate Limit Resets',
      metric: {
        id: 'rateLimitResets',
        label: 'Rate Limit Resets',
        values: [{ number: 1, kind: 'count', label: 'available', estimated: false }],
        expiriesAt: ['2026-02-20T19:00:00Z'],
      },
      now: Date.parse('2026-02-20T16:00:00Z'),
      resetDisplay: 'countdown',
      timeFormat: 'twentyFourHour',
    });

    await fireEvent.click(screen.getByRole('button', { name: 'Rate Limit Resets: 1 available' }));
    await fireEvent.click(screen.getByRole('button', { name: /Use reset expiring/ }));
    expect(mocks.invoke).not.toHaveBeenCalled();
    expect(screen.getByRole('group', { name: 'Use this reset?' })).toHaveAccessibleDescription(
      "Immediately reset your usage limits. This can't be undone.",
    );
    expect(
      screen.getByText("Immediately reset your usage limits. This can't be undone."),
    ).toBeInTheDocument();
    await waitFor(() => expect(screen.getByRole('button', { name: 'Cancel' })).toHaveFocus());
    await fireEvent.click(screen.getByRole('button', { name: 'Use reset' }));

    await waitFor(() =>
      expect(mocks.invoke).toHaveBeenCalledWith('claim_reset_credit', {
        providerId: 'codex',
        expiresAt: '2026-02-20T19:00:00Z',
        redeemRequestId: expect.any(String),
      }),
    );
    expect(await screen.findByText('Reset applied.')).toBeInTheDocument();
  });

  it('claims the chosen grant when two resets share an expiry', async () => {
    mocks.invoke.mockResolvedValue('success');
    render(ValueMetric, {
      providerId: 'claude',
      label: 'Rate Limit Resets',
      metric: {
        id: 'rateLimitResets',
        label: 'Rate Limit Resets',
        values: [{ number: 2, kind: 'count', label: 'available', estimated: false }],
        expiriesAt: ['2026-02-20T19:00:00Z', '2026-02-20T19:00:00Z'],
        resets: [
          {
            grantId: 'first',
            expiresAt: '2026-02-20T19:00:00Z',
            claimable: true,
            next: false,
            restores: [],
          },
          {
            grantId: 'second',
            expiresAt: '2026-02-20T19:00:00Z',
            claimable: true,
            next: false,
            restores: ['Session', 'Weekly'],
          },
        ],
      },
      now: Date.parse('2026-02-20T16:00:00Z'),
      resetDisplay: 'countdown',
      timeFormat: 'twentyFourHour',
    });

    await fireEvent.click(screen.getByRole('button', { name: 'Rate Limit Resets: 2 available' }));
    const uses = screen.getAllByRole('button', { name: /Use reset expiring/ });
    expect(uses).toHaveLength(2);
    await fireEvent.click(uses[1]);
    expect(screen.getByRole('group', { name: 'Use this reset?' })).toHaveAccessibleDescription(
      "Refills your Session and Weekly limits now. This can't be undone.",
    );
    await fireEvent.click(screen.getByRole('button', { name: 'Use reset' }));

    await waitFor(() =>
      expect(mocks.invoke).toHaveBeenCalledWith('claim_reset_credit', {
        providerId: 'claude',
        expiresAt: '2026-02-20T19:00:00Z',
        grantId: 'second',
        redeemRequestId: expect.any(String),
      }),
    );
  });

  function renderClaudeResets() {
    render(ValueMetric, {
      providerId: 'claude',
      label: 'Rate Limit Resets',
      metric: {
        id: 'rateLimitResets',
        label: 'Rate Limit Resets',
        values: [{ number: 2, kind: 'count', label: 'available', estimated: false }],
        expiriesAt: ['2026-02-20T19:00:00Z', '2026-02-21T19:00:00Z'],
        resets: [
          {
            grantId: 'first',
            expiresAt: '2026-02-20T19:00:00Z',
            claimable: true,
            next: true,
            restores: [],
          },
          {
            grantId: 'second',
            expiresAt: '2026-02-21T19:00:00Z',
            claimable: true,
            next: false,
            restores: [],
          },
        ],
      },
      now: Date.parse('2026-02-20T16:00:00Z'),
      resetDisplay: 'countdown',
      timeFormat: 'twentyFourHour',
    });
  }

  async function claimSecondReset() {
    await fireEvent.click(screen.getAllByRole('button', { name: /Use reset expiring/ })[1]);
    await fireEvent.click(screen.getByRole('button', { name: 'Use reset' }));
  }

  it.each([
    ['notNextGrant', /^Claude wants the reset expiring .*\d.* used first\. Nothing was used\.$/],
    ['cooldown', 'Resets are cooling down after a recent one. Nothing was used; try again later.'],
    ['paused', 'This reset is paused for now. Nothing was used.'],
    [
      'resetUnconfirmed',
      "Claude hasn't confirmed this reset yet. The list was refreshed; use it again only if it's still listed.",
    ],
    [
      'stampIndeterminate',
      "Claude couldn't tell whether this reset was recorded. The list was refreshed; use it again only if it's still listed.",
    ],
  ])('explains the %s claim outcome', async (outcome, message) => {
    mocks.invoke.mockResolvedValue(outcome);
    renderClaudeResets();
    await fireEvent.click(screen.getByRole('button', { name: 'Rate Limit Resets: 2 available' }));
    await claimSecondReset();
    expect(await screen.findByRole('status')).toHaveTextContent(message);
  });

  it('retries an unconfirmed claim under its first request id', async () => {
    mocks.invoke.mockResolvedValueOnce('resetUnconfirmed').mockResolvedValueOnce('success');
    renderClaudeResets();
    await fireEvent.click(screen.getByRole('button', { name: 'Rate Limit Resets: 2 available' }));
    await claimSecondReset();
    await screen.findByText(/hasn't confirmed/);
    await claimSecondReset();
    expect(await screen.findByText('Reset applied.')).toBeInTheDocument();

    const [first, retry] = mocks.invoke.mock.calls.map(([, args]) => args.redeemRequestId);
    expect(retry).toBe(first);
  });

  it('lists resets that cannot be used now without offering them', async () => {
    render(ValueMetric, {
      providerId: 'claude',
      label: 'Rate Limit Resets',
      metric: {
        id: 'rateLimitResets',
        label: 'Rate Limit Resets',
        values: [{ number: 2, kind: 'count', label: 'available', estimated: false }],
        expiriesAt: ['2026-02-20T19:00:00Z', '2026-02-21T19:00:00Z'],
        resets: [
          {
            grantId: 'paused',
            expiresAt: '2026-02-20T19:00:00Z',
            claimable: false,
            next: false,
            restores: ['Session'],
          },
          {
            grantId: 'ready',
            expiresAt: '2026-02-21T19:00:00Z',
            claimable: true,
            next: false,
            restores: ['Session'],
          },
        ],
      },
      now: Date.parse('2026-02-20T16:00:00Z'),
      resetDisplay: 'countdown',
      timeFormat: 'twentyFourHour',
    });

    await fireEvent.click(screen.getByRole('button', { name: 'Rate Limit Resets: 2 available' }));
    expect(screen.getAllByRole('button', { name: /Use reset expiring/ })).toHaveLength(1);
    expect(screen.getByText('Not usable now')).toBeInTheDocument();
    await fireEvent.click(screen.getByRole('button', { name: /Use reset expiring/ }));
    expect(screen.getByRole('group', { name: 'Use this reset?' })).toHaveAccessibleDescription(
      "Refills your Session limit now. This can't be undone.",
    );
  });

  it('keeps reset confirmation open when focus moves into the detail panel', async () => {
    vi.useFakeTimers();
    try {
      render(ValueMetric, {
        providerId: 'codex',
        label: 'Rate Limit Resets',
        metric: {
          id: 'rateLimitResets',
          label: 'Rate Limit Resets',
          values: [{ number: 1, kind: 'count', label: 'available', estimated: false }],
          expiriesAt: ['2026-02-20T19:00:00Z'],
        },
        now: Date.parse('2026-02-20T16:00:00Z'),
        resetDisplay: 'countdown',
        timeFormat: 'twentyFourHour',
      });

      const trigger = screen.getByRole('button', { name: 'Rate Limit Resets: 1 available' });
      trigger.focus();
      await fireEvent.click(trigger);

      const use = screen.getByRole('button', { name: /Use reset expiring/ });
      use.focus();
      await fireEvent.click(use);
      await vi.advanceTimersByTimeAsync(181);

      expect(screen.getByText('Use this reset?')).toBeInTheDocument();
      expect(screen.getByRole('button', { name: 'Cancel' })).toHaveFocus();
      expect(screen.getByRole('dialog', { name: 'Rate Limit Resets details' })).toBeVisible();
      expect(mocks.invoke).not.toHaveBeenCalled();
    } finally {
      vi.useRealTimers();
    }
  });

  it('behaves as an anchored popover and closes with Escape', async () => {
    vi.useFakeTimers();
    try {
      render(ValueMetric, {
        providerId: 'codex',
        label: 'Rate Limit Resets',
        metric: {
          id: 'rateLimitResets',
          label: 'Rate Limit Resets',
          values: [{ number: 1, kind: 'count', label: 'available', estimated: false }],
          expiriesAt: ['2026-02-20T19:00:00Z'],
        },
        now: Date.parse('2026-02-20T16:00:00Z'),
        resetDisplay: 'countdown',
        timeFormat: 'twentyFourHour',
      });

      await fireEvent.click(screen.getByRole('button', { name: 'Rate Limit Resets: 1 available' }));
      expect(screen.queryByLabelText('Drag Rate Limit Resets panel')).not.toBeInTheDocument();
      expect(
        screen.queryByRole('button', { name: 'Close Rate Limit Resets' }),
      ).not.toBeInTheDocument();

      const use = screen.getByRole('button', { name: /Use reset expiring/ });
      await fireEvent.click(use);
      let cancel = screen.getByRole('button', { name: 'Cancel' });
      await vi.waitFor(() => expect(cancel).toHaveFocus());
      await fireEvent.click(cancel);
      expect(screen.queryByText('Use this reset?')).not.toBeInTheDocument();
      let restoredUse = screen.getByRole('button', { name: /Use reset expiring/ });
      await vi.waitFor(() => expect(restoredUse).toHaveFocus());

      await fireEvent.click(restoredUse);
      cancel = screen.getByRole('button', { name: 'Cancel' });
      await vi.waitFor(() => expect(cancel).toHaveFocus());
      await fireEvent.keyDown(cancel, { key: 'Escape' });
      expect(screen.queryByText('Use this reset?')).not.toBeInTheDocument();
      const dialog = screen.getByRole('dialog', { name: 'Rate Limit Resets details' });
      expect(dialog).toBeVisible();
      restoredUse = screen.getByRole('button', { name: /Use reset expiring/ });
      await vi.waitFor(() => expect(restoredUse).toHaveFocus());
      await fireEvent.mouseLeave(dialog);
      await vi.advanceTimersByTimeAsync(181);
      expect(dialog).toBeVisible();

      await fireEvent.keyDown(restoredUse, { key: 'Escape' });
      expect(
        screen.queryByRole('dialog', { name: 'Rate Limit Resets details' }),
      ).not.toBeInTheDocument();
      await vi.waitFor(() =>
        expect(
          screen.getByRole('button', { name: 'Rate Limit Resets: 1 available' }),
        ).toHaveFocus(),
      );
      await vi.advanceTimersByTimeAsync(351);
      expect(
        screen.queryByRole('dialog', { name: 'Rate Limit Resets details' }),
      ).not.toBeInTheDocument();
    } finally {
      vi.useRealTimers();
    }
  });
});
