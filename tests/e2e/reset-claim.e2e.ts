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
