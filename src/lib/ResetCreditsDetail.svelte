<script lang="ts">
  import { tick } from 'svelte';
  import { SvelteMap } from 'svelte/reactivity';
  import { claimResetCredit } from './backend';
  import { formatReset } from './pacing';
  import type { ResetClaimOutcome, ResetEntry } from './types';

  interface Props {
    providerId: string;
    title: string;
    count: number;
    expiries: string[];
    resets: ResetEntry[];
    now: number;
    timeFormat: 'system' | 'twelveHour' | 'twentyFourHour';
    top: number;
    onEnter: () => void;
    onLeave: () => void;
    onDismiss: () => void;
  }

  let {
    providerId,
    title,
    count,
    expiries,
    resets,
    now,
    timeFormat,
    top,
    onEnter,
    onLeave,
    onDismiss,
  }: Props = $props();
  let confirmingEntry = $state<string | null>(null);
  let pendingEntry = $state<string | null>(null);
  let result = $state<{ outcome: ResetClaimOutcome } | null>(null);
  let dialogElement: HTMLDivElement | undefined;
  let cancelButton = $state<HTMLButtonElement>();
  let claimTriggerIndex = $state<number | null>(null);
  const requestIds = new SvelteMap<string, string>();

  // Resets listed with their grant are claimed by it; others by their expiry alone.
  const sources = $derived(
    resets.length > 0
      ? [...resets].sort((a, b) => Date.parse(a.expiresAt) - Date.parse(b.expiresAt))
      : [...expiries].sort().map((expiresAt) => ({
          grantId: null,
          expiresAt,
          claimable: true,
          next: false,
          restores: [] as string[],
        })),
  );

  const entries = $derived(
    sources.map(({ grantId, expiresAt: expiry, claimable, next, restores }, index) => {
      const timestamp = new Date(expiry).getTime();
      const remaining = timestamp - now;
      const severity =
        remaining <= 48 * 60 * 60 * 1000
          ? 'critical'
          : remaining <= 7 * 24 * 60 * 60 * 1000
            ? 'warning'
            : 'normal';
      const relative = formatReset(expiry, now, 'countdown', timeFormat).replace(
        /^Resets(?: in)?\s*/,
        '',
      );
      const exact = formatReset(expiry, now, 'exact', timeFormat).replace(/^Resets\s*/, '');
      const imminent = relative === 'soon';
      return {
        id: `${grantId ?? ''}:${expiry}:${index}`,
        claimKey: grantId ?? expiry,
        grantId,
        expiry,
        claimable,
        next,
        confirmation: confirmationMessage(restores),
        number: index + 1,
        severity,
        exact: imminent ? 'Expiring soon' : exact,
        relative: imminent ? null : relative,
      };
    }),
  );

  function confirmationMessage(restores: string[]) {
    if (restores.length === 0) return "Immediately reset your usage limits. This can't be undone.";
    const last = restores[restores.length - 1];
    const limits =
      restores.length === 1
        ? `${last} limit`
        : `${restores.slice(0, -1).join(', ')} and ${last} limits`;
    return `Refills your ${limits} now. This can't be undone.`;
  }

  // The backend refreshes the reset list before it answers, so an uncertain outcome already shows
  // whether the reset is still there.
  const uncertainRetry = "The list was refreshed; use it again only if it's still listed.";
  const resultMessages: Record<ResetClaimOutcome, string> = {
    success: 'Reset applied.',
    nothingToReset: 'No active limit needs resetting.',
    noCredit: 'This reset is no longer available.',
    notNextGrant: 'Claude wants another reset used first. Nothing was used.',
    cooldown: 'Resets are cooling down after a recent one. Nothing was used; try again later.',
    paused: 'This reset is paused for now. Nothing was used.',
    resetUnconfirmed: `Claude hasn't confirmed this reset yet. ${uncertainRetry}`,
    stampIndeterminate: `Claude couldn't tell whether this reset was recorded. ${uncertainRetry}`,
    failed: 'Could not use this reset. Try again.',
  };
  const nextEntry = $derived(entries.find((entry) => entry.next));

  const resultMessage = $derived.by(() => {
    if (!result) return null;
    if (result.outcome === 'notNextGrant' && nextEntry) {
      return `Claude wants the reset expiring ${nextEntry.exact} used first. Nothing was used.`;
    }
    return resultMessages[result.outcome] ?? resultMessages.failed;
  });

  // A claim that may have landed keeps its request id, so a retry can't spend a second reset.
  function keepsRequestId(outcome: ResetClaimOutcome) {
    return (
      outcome === 'failed' || outcome === 'resetUnconfirmed' || outcome === 'stampIndeterminate'
    );
  }

  function handleKeydown(event: KeyboardEvent) {
    if (event.key !== 'Escape') return;
    event.preventDefault();
    event.stopPropagation();
    if (confirmingEntry) {
      void cancelClaim();
      return;
    }
    if (!pendingEntry) onDismiss();
  }

  async function beginClaim(entry: (typeof entries)[number], triggerIndex: number) {
    confirmingEntry = entry.id;
    claimTriggerIndex = triggerIndex;
    result = null;
    if (!requestIds.has(entry.claimKey)) {
      requestIds.set(
        entry.claimKey,
        globalThis.crypto?.randomUUID?.() ?? `${Date.now()}-${Math.random().toString(16).slice(2)}`,
      );
    }
    await tick();
    cancelButton?.focus();
  }

  async function cancelClaim() {
    if (pendingEntry) return;
    const triggerIndex = claimTriggerIndex;
    confirmingEntry = null;
    await tick();
    if (triggerIndex !== null) {
      dialogElement
        ?.querySelector<HTMLButtonElement>(`[data-reset-trigger="${triggerIndex}"]`)
        ?.focus();
    }
    claimTriggerIndex = null;
  }

  async function confirmClaim(entry: (typeof entries)[number]) {
    const requestId = requestIds.get(entry.claimKey);
    if (!requestId || pendingEntry) return;
    pendingEntry = entry.id;
    let outcome: ResetClaimOutcome;
    try {
      outcome = await claimResetCredit(providerId, entry.expiry, entry.grantId, requestId);
    } catch {
      outcome = 'failed';
    }
    result = { outcome };
    pendingEntry = null;
    confirmingEntry = null;
    claimTriggerIndex = null;
    if (!keepsRequestId(outcome)) requestIds.delete(entry.claimKey);
    await tick();
    dialogElement?.focus();
  }
</script>

<svelte:window onkeydowncapture={handleKeydown} />

<div
  bind:this={dialogElement}
  class="reset-credits-detail"
  style={`top:${top}px`}
  role="dialog"
  tabindex="-1"
  aria-label={`${title} details`}
  onmouseenter={onEnter}
  onfocusin={onEnter}
  onmouseleave={() => {
    if (!confirmingEntry && !pendingEntry && !dialogElement?.contains(document.activeElement)) {
      onLeave();
    }
  }}
>
  <div class="reset-detail-body">
    {#if resultMessage}
      <div
        class:reset-result-error={result?.outcome === 'failed'}
        class="reset-result"
        role="status"
      >
        {resultMessage}
      </div>
    {/if}
    {#if entries.length > 0}
      <div class="reset-timeline">
        {#each entries as entry, index (entry.id)}
          <div class="reset-entry-shell">
            <div class="reset-rail" aria-hidden="true">
              <i class:reset-rail-hidden={index === 0}></i>
              <b class="reset-node reset-node--{entry.severity}">{entry.number}</b>
              <i class:reset-rail-hidden={index === entries.length - 1}></i>
            </div>
            <div class="reset-entry-content">
              {#if confirmingEntry === entry.id}
                <!-- biome-ignore lint/a11y/useSemanticElements: Groups the controls of an inline reset confirmation. -->
                <div
                  class="reset-confirm"
                  role="group"
                  aria-labelledby={`reset-confirm-title-${index}`}
                  aria-describedby={`reset-confirm-message-${index}`}
                >
                  <strong id={`reset-confirm-title-${index}`}>Use this reset?</strong>
                  <span id={`reset-confirm-message-${index}`}>{entry.confirmation}</span>
                  <div>
                    <button
                      class="reset-confirm-primary"
                      type="button"
                      disabled={pendingEntry !== null}
                      onclick={() => confirmClaim(entry)}
                    >
                      {pendingEntry === entry.id ? 'Resetting…' : 'Use reset'}
                    </button>
                    <button
                      bind:this={cancelButton}
                      type="button"
                      disabled={pendingEntry !== null}
                      onclick={() => void cancelClaim()}
                    >
                      Cancel
                    </button>
                  </div>
                </div>
              {:else}
                <div class="reset-entry">
                  <span>{entry.exact}</span>
                  <div class="reset-trailing">
                    {#if !entry.claimable}
                      <small class="reset-unusable">Not usable now</small>
                    {:else}
                      {#if entry.relative}
                        <small>{entry.relative}</small>
                      {/if}
                      <button
                        class="reset-use"
                        type="button"
                        data-reset-trigger={index}
                        aria-label={`Use reset expiring ${entry.exact}`}
                        disabled={pendingEntry !== null}
                        onclick={() => void beginClaim(entry, index)}
                      >
                        Use
                      </button>
                    {/if}
                  </div>
                </div>
              {/if}
            </div>
          </div>
        {/each}
      </div>
    {:else if count > 0}
      <div class="reset-empty">
        <strong>{count} available</strong>
        <span>Expiry times unavailable</span>
      </div>
    {:else}
      <div class="reset-empty"><span>No rate limit resets available</span></div>
    {/if}
  </div>
</div>

<style>
  :global {
    .reset-credits-detail {
      position: fixed;
      right: 8px;
      z-index: 100;
      box-sizing: border-box;
      width: 250px;
      max-height: calc(100vh - 16px);
      overflow: hidden;
      border: 1px solid var(--separator);
      border-radius: 11px;
      color: var(--text);
      background: color-mix(in srgb, var(--tray) 98%, transparent);
      box-shadow:
        0 10px 28px rgba(0, 0, 0, 0.22),
        0 2px 7px rgba(0, 0, 0, 0.12);
      backdrop-filter: blur(16px);
      animation: reset-detail-in 120ms ease-out both;
    }

    .reset-detail-body {
      max-height: calc(100vh - 16px);
      padding: 14px;
      overflow-y: auto;
    }

    .reset-timeline {
      display: grid;
    }

    .reset-result {
      margin-bottom: 8px;
      padding: 7px 8px;
      border-radius: 7px;
      color: var(--text);
      background: color-mix(in srgb, var(--meter-fill) 16%, transparent);
      font-size: 10px;
    }

    .reset-result-error {
      color: var(--error);
      background: var(--error-bg);
    }

    .reset-entry-shell {
      display: grid;
      grid-template-columns: 18px minmax(0, 1fr);
      gap: 10px;
    }

    .reset-entry-content {
      min-width: 0;
      padding: 3px 0;
    }

    .reset-entry {
      display: flex;
      height: 30px;
      align-items: center;
      justify-content: space-between;
      gap: 8px;
      font-size: 11px;
      line-height: 14px;
    }

    .reset-entry > span {
      overflow: hidden;
      font-weight: 550;
      text-overflow: ellipsis;
      white-space: nowrap;
    }

    .reset-trailing {
      position: relative;
      display: flex;
      align-items: center;
      justify-content: flex-end;
    }

    .reset-trailing > small {
      color: var(--secondary);
      font: inherit;
      font-variant-numeric: tabular-nums;
      white-space: nowrap;
      transition: opacity 100ms ease;
    }

    .reset-use,
    .reset-confirm button {
      min-height: 22px;
      padding: 2px 8px;
      border: 1px solid var(--separator);
      border-radius: 6px;
      color: var(--text);
      background: var(--card);
      font: inherit;
      font-size: 10px;
      cursor: default;
    }

    .reset-use {
      position: absolute;
      right: 0;
      opacity: 0;
      transition: opacity 100ms ease;
    }

    .reset-entry:hover .reset-trailing > small:not(.reset-unusable),
    .reset-entry:focus-within .reset-trailing > small:not(.reset-unusable) {
      opacity: 0;
    }

    .reset-confirm {
      display: grid;
      gap: 8px;
      margin: 1px 0 5px;
      padding: 10px;
      border-radius: 8px;
      background: color-mix(in srgb, var(--text) 4%, transparent);
      font-size: 10px;
      animation: reset-confirm-in 150ms ease-out both;
    }

    .reset-confirm > span {
      color: var(--secondary);
      line-height: 14px;
    }

    .reset-confirm > div {
      display: flex;
      gap: 8px;
    }

    .reset-confirm > div > button {
      flex: 1;
    }

    .reset-confirm .reset-confirm-primary {
      color: white;
      background: var(--meter-fill);
      font-weight: 600;
    }

    .reset-use:disabled,
    .reset-confirm button:disabled {
      opacity: 0.55;
    }

    .reset-entry:hover .reset-use,
    .reset-entry:focus-within .reset-use {
      opacity: 1;
    }

    .reset-rail {
      display: grid;
      height: 100%;
      grid-template-rows: 8px 18px 1fr;
      justify-items: center;
      align-items: center;
    }

    .reset-rail > i {
      width: 1px;
      height: 100%;
      background: var(--separator);
    }

    .reset-rail > .reset-rail-hidden {
      opacity: 0;
    }

    .reset-node {
      display: grid;
      width: 18px;
      height: 18px;
      place-items: center;
      border-radius: 50%;
      color: white;
      background: var(--meter-fill);
      font-size: 11px;
      font-weight: 600;
      line-height: 1;
    }

    .reset-node--warning {
      color: #171719;
      background: var(--meter-warning);
    }

    .reset-node--critical {
      background: var(--meter-critical);
    }

    .reset-empty {
      display: grid;
      justify-items: center;
      gap: 4px;
      padding: 12px 4px 8px;
      color: var(--secondary);
      font-size: 11px;
      line-height: 15px;
      text-align: center;
    }

    .reset-empty strong {
      color: var(--text);
      font-weight: 650;
    }

    @keyframes reset-detail-in {
      from {
        opacity: 0;
        transform: translateY(-2px) scale(0.98);
      }
      to {
        opacity: 1;
        transform: translateY(0) scale(1);
      }
    }

    @keyframes reset-confirm-in {
      from {
        opacity: 0;
        transform: scale(0.97);
        transform-origin: top;
      }
      to {
        opacity: 1;
        transform: scale(1);
      }
    }

    :root[data-density='compact'] .reset-entry {
      height: 26px;
      font-size: 10px;
    }
  }
</style>
