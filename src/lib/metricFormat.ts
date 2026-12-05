import type { AppSettings } from './types';

export type MetricNumberKind = 'percent' | 'dollars' | 'count';
export type MetricNumberStyle = 'tray' | 'row' | 'full';

const compactFormatter = new Intl.NumberFormat('en-US', {
  notation: 'compact',
  maximumFractionDigits: 1,
});
const rowNumberFormatter = new Intl.NumberFormat('en-US', {
  minimumFractionDigits: 0,
  maximumFractionDigits: 1,
});
const fullNumberFormatter = new Intl.NumberFormat('en-US', {
  minimumFractionDigits: 0,
  maximumFractionDigits: 1,
});
const moneyFormatters = new Map<string, Intl.NumberFormat>();

function moneyFormatter(currency: string, kind: 'compact' | 'cents' | 'whole' | 'plain') {
  const key = `${currency}:${kind}`;
  let formatter = moneyFormatters.get(key);
  if (!formatter) {
    formatter = new Intl.NumberFormat('en-US', {
      style: 'currency',
      currency,
      ...(kind === 'compact'
        ? { notation: 'compact', maximumFractionDigits: 1 }
        : kind === 'whole'
          ? { minimumFractionDigits: 0, maximumFractionDigits: 0 }
          : { minimumFractionDigits: 2, maximumFractionDigits: 2 }),
      ...(kind === 'plain' ? { useGrouping: false } : {}),
    });
    moneyFormatters.set(key, formatter);
  }
  return formatter;
}

/** A provider's ISO 4217 code when Intl accepts it, otherwise USD. */
function currencyCode(currency?: string | null) {
  const code = currency?.trim().toUpperCase();
  if (!code || !/^[A-Z]{3}$/.test(code)) return 'USD';
  try {
    moneyFormatter(code, 'cents');
    return code;
  } catch {
    return 'USD';
  }
}

/** An amount with two decimals and no grouping, as in quota readings. */
export function formatCurrencyAmount(value: number, currency?: string | null) {
  return moneyFormatter(currencyCode(currency), 'plain').format(value);
}

export function formatMetricNumber(
  value: number,
  kind: MetricNumberKind,
  style: MetricNumberStyle,
  currency?: string | null,
) {
  if (!Number.isFinite(value)) return '—';
  if (kind === 'percent') return `${Math.round(Math.min(100, Math.max(0, value)))}%`;
  if (kind === 'dollars') {
    const code = currencyCode(currency);
    if (Math.abs(value) >= 1000 && style !== 'full') {
      return moneyFormatter(code, 'compact').format(value);
    }
    return moneyFormatter(code, style === 'tray' ? 'whole' : 'cents').format(value);
  }
  if (style !== 'full' && Math.abs(value) >= 1000) return compactFormatter.format(value);
  return (style === 'full' ? fullNumberFormatter : rowNumberFormatter).format(value);
}

export function formatMetricValue(
  value: number,
  kind: MetricNumberKind,
  style: MetricNumberStyle,
  label?: string,
  currency?: string | null,
) {
  const formatted = formatMetricNumber(value, kind, style, currency);
  return label ? `${formatted} ${label}` : formatted;
}

export function formatUsageCost(
  value: number,
  estimateComplete: boolean,
  style: MetricNumberStyle = 'row',
) {
  const cost = formatMetricNumber(value, 'dollars', style);
  return estimateComplete ? cost : `${cost} partial`;
}

export function formatSpendValue(
  value: number,
  metric: AppSettings['totalSpendMetric'],
  style: MetricNumberStyle = 'row',
) {
  if (metric === 'tokens') return formatMetricNumber(value, 'count', style);
  const dollars = formatMetricNumber(value, 'dollars', style);
  return metric === 'costPerMillion' ? `${dollars}/MTok` : dollars;
}

export function totalSpendRingCenter(value: number, metric: AppSettings['totalSpendMetric']) {
  if (metric === 'cost') {
    return { primary: formatMetricNumber(value, 'dollars', 'tray'), unit: 'dollars' };
  }
  if (metric === 'costPerMillion') {
    return { primary: formatMetricNumber(value, 'dollars', 'row'), unit: 'MTok' };
  }
  const magnitude = Math.abs(value);
  if (magnitude >= 1_000_000_000) {
    return { primary: rowNumberFormatter.format(value / 1_000_000_000), unit: 'billion' };
  }
  if (magnitude >= 1_000_000) {
    return { primary: rowNumberFormatter.format(value / 1_000_000), unit: 'million' };
  }
  if (magnitude >= 1_000) {
    return { primary: rowNumberFormatter.format(value / 1_000), unit: 'thousand' };
  }
  return { primary: rowNumberFormatter.format(value), unit: 'tokens' };
}
