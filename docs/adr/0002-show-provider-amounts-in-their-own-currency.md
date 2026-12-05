# Show provider amounts in their own currency

OpenQuota never converts currencies. **Estimated spend** stays in USD because the model price
catalogs are in USD. An amount reported by a provider, such as Claude Extra Usage, is shown in the
currency the provider reports. Quota windows and metric values carry an optional ISO 4217
`currency`, used only for formatting; when it is absent the amount is in USD, so providers that
report dollars need no change.

## Consequences

- Only the provider mapper decides an amount's currency. A code it cannot read is dropped, and the
  amount falls back to USD as before. The interface also falls back to USD for a code it cannot
  format.
- Amounts in different currencies are never summed or compared. Today no view does either: each
  quota window holds its used amount and limit in one currency, a value metric lists its values
  side by side, and total spend sums only estimated spend. A new aggregate must keep amounts
  apart by currency rather than add them into one figure.
- The dollar-specific formats stay. If more providers report other currencies, a later step can
  replace them with a generic money type that pairs each amount with its currency.
