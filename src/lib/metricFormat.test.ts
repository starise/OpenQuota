import { describe, expect, it } from 'vitest';
import {
  formatCurrencyAmount,
  formatMetricNumber,
  formatMetricValue,
  formatSpendValue,
  totalSpendRingCenter,
} from './metricFormat';

describe('shared metric formatting', () => {
  it('keeps row values compact and tooltip values exact', () => {
    expect(formatMetricNumber(2059.07, 'dollars', 'row')).toBe('$2.1K');
    expect(formatMetricNumber(2059.07, 'dollars', 'full')).toBe('$2,059.07');
    expect(formatMetricValue(1_506_025_363, 'count', 'row', 'tokens')).toBe('1.5B tokens');
    expect(formatMetricValue(1_506_025_363, 'count', 'full', 'tokens')).toBe(
      '1,506,025,363 tokens',
    );
  });

  it('keeps the sign of negative dollar values in front of the symbol', () => {
    expect(formatMetricNumber(-2, 'dollars', 'row')).toBe('-$2.00');
    expect(formatMetricNumber(-2, 'dollars', 'tray')).toBe('-$2');
    expect(formatMetricNumber(-1500, 'dollars', 'row')).toBe('-$1.5K');
    expect(formatMetricNumber(-1500, 'dollars', 'full')).toBe('-$1,500.00');
  });

  it('formats total spend consistently across its surfaces', () => {
    expect(formatSpendValue(2059.07, 'cost')).toBe('$2.1K');
    expect(formatSpendValue(2059.07, 'cost', 'full')).toBe('$2,059.07');
    expect(totalSpendRingCenter(2059.07, 'cost')).toEqual({
      primary: '$2.1K',
      unit: 'dollars',
    });
    expect(totalSpendRingCenter(461_800_000, 'tokens')).toEqual({
      primary: '461.8',
      unit: 'million',
    });
  });

  it('formats provider amounts in their own currency', () => {
    expect(formatMetricNumber(12.5, 'dollars', 'row', 'EUR')).toBe('€12.50');
    expect(formatMetricNumber(12.4, 'dollars', 'tray', 'EUR')).toBe('€12');
    expect(formatMetricNumber(-2059.07, 'dollars', 'row', 'EUR')).toBe('-€2.1K');
    expect(formatMetricNumber(2059.07, 'dollars', 'full', 'GBP')).toBe('£2,059.07');
    expect(formatMetricValue(12.5, 'dollars', 'row', 'spent', 'EUR')).toBe('€12.50 spent');
  });

  it('falls back to USD when the currency is missing or invalid', () => {
    expect(formatMetricNumber(12.5, 'dollars', 'row', null)).toBe('$12.50');
    expect(formatMetricNumber(12.5, 'dollars', 'row', 'euro')).toBe('$12.50');
    expect(formatCurrencyAmount(2059.07)).toBe('$2059.07');
    expect(formatCurrencyAmount(2059.07, 'EUR')).toBe('€2059.07');
    expect(formatCurrencyAmount(1.5, '')).toBe('$1.50');
  });
});
