import { expect, openApp, test } from './support';

function claimCalls() {
  return (
    window.__OPENQUOTA_E2E__?.calls.filter(({ command }) => command === 'claim_reset_credit') ?? []
  );
}

test('confirms and claims the chosen Claude reset by its grant', async ({ page }) => {
  await openApp(page);
  await page.getByRole('button', { name: 'Rate Limit Resets: 3 available' }).click();
  const dialog = page.getByRole('dialog', { name: 'Rate Limit Resets details' });
  await expect(dialog).toBeVisible();

  const uses = dialog.getByRole('button', { name: /Use reset expiring/ });
  await expect(uses).toHaveCount(2);
  await expect(dialog.getByText('Not usable now')).toBeVisible();

  await uses.nth(1).focus();
  await page.keyboard.press('Enter');
  const confirmation = dialog.getByRole('group', { name: 'Use this reset?' });
  await expect(confirmation).toHaveAccessibleDescription(
    "Refills your Session and Weekly limits now. This can't be undone.",
  );
  await expect(dialog.getByRole('button', { name: 'Cancel' })).toBeFocused();
  expect(await page.evaluate(claimCalls)).toEqual([]);

  await dialog.getByRole('button', { name: 'Use reset', exact: true }).click();
  await expect(dialog.getByRole('status')).toHaveText('Reset applied.');
  await expect(dialog).toBeFocused();
  expect(await page.evaluate(claimCalls)).toEqual([
    {
      command: 'claim_reset_credit',
      args: {
        providerId: 'claude',
        expiresAt: '2099-01-02T00:00:00Z',
        grantId: 'second',
        redeemRequestId: expect.any(String),
      },
    },
  ]);
});

test('explains an unconfirmed claim and retries it under the same request', async ({ page }) => {
  await openApp(page);
  await page.evaluate(() => window.__OPENQUOTA_E2E__?.setClaimOutcome('resetUnconfirmed'));
  await page.getByRole('button', { name: 'Rate Limit Resets: 3 available' }).click();
  const dialog = page.getByRole('dialog', { name: 'Rate Limit Resets details' });
  const confirm = dialog.getByRole('button', { name: 'Use reset', exact: true });

  await dialog
    .getByRole('button', { name: /Use reset expiring/ })
    .first()
    .click();
  await confirm.click();
  await expect(dialog.getByRole('status')).toHaveText(
    "Claude hasn't confirmed this reset yet. The list was refreshed; use it again only if it's still listed.",
  );
  await expect(dialog).toBeFocused();

  await page.evaluate(() => window.__OPENQUOTA_E2E__?.setClaimOutcome('success'));
  await dialog
    .getByRole('button', { name: /Use reset expiring/ })
    .first()
    .click();
  await confirm.click();
  await expect(dialog.getByRole('status')).toHaveText('Reset applied.');

  const [first, retry] = await page.evaluate(claimCalls);
  expect(first.args.grantId).toBe('first');
  expect(retry.args.redeemRequestId).toBe(first.args.redeemRequestId);
});
