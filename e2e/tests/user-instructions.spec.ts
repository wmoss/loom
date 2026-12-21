import { test, expect } from '../fixtures/weaver';

// The Personal → Instructions tab: a self-contained editor over
// `preferences.instructions.get`/`.set`. The fixture wipes `user_preferences`
// between tests, so the stored value starts empty every run.

const MAX_BYTES = 64 * 1024;

test.describe('settings · personal instructions', () => {
  test('save, preview, persist, over-limit, and clear', async ({ page, weaver }) => {
    // The tab is deep-linkable and sits in the Personal scope.
    await page.goto(`${weaver.baseUrl}/settings?tab=instructions`);
    const panel = page.getByTestId('user-instructions-panel');
    await expect(panel).toBeVisible();
    await expect(
      page.getByRole('complementary').getByTestId('settings-category-instructions'),
    ).toBeVisible();

    const input = page.getByTestId('user-instructions-input');
    const save = page.getByTestId('user-instructions-save');
    const clear = page.getByTestId('user-instructions-clear');
    const count = page.getByTestId('user-instructions-byte-count');

    // Nothing stored yet: clean draft, both actions idle.
    await expect(input).toHaveValue('');
    await expect(save).toBeDisabled();
    await expect(clear).toBeDisabled();
    await expect(count).toHaveText(`0 / 65,536 bytes`);

    // Multi-byte UTF-8 characters count by encoded bytes, not code points.
    await input.fill('你'.repeat(3));
    await expect(count).toHaveText('9 / 65,536 bytes');
    await expect(panel.getByText(/Unsaved changes/)).toBeVisible();

    // Save markdown; the live counter tracks UTF-8 bytes as it is typed.
    const markdown = '# Review habits\n\n- Keep commits small\n- Explain the why';
    await input.fill(markdown);
    await expect(count).toHaveText(`${markdown.length} / 65,536 bytes`);
    await expect(save).toBeEnabled();
    await save.click();
    await expect(panel.getByText('Saved your instructions.')).toBeVisible();
    await expect(panel.getByText(/Unsaved changes/)).toBeHidden();
    await expect(save).toBeDisabled();
    await expect(clear).toBeEnabled();

    // Trailing whitespace matches the server's trimmed value, so Save stays idle.
    await input.fill(`${markdown}\n`);
    await expect(save).toBeDisabled();

    // The server is the source of truth.
    const stored = (await (
      await fetch(`${weaver.baseUrl}/api/preferences/instructions/get`, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: '{}',
      })
    ).json()) as { instructions: string; updated_at: string | null };
    expect(stored.instructions).toBe(markdown);
    expect(stored.updated_at).not.toBeNull();

    // Preview renders the stored markdown instead of the textarea.
    await page.getByTestId('user-instructions-mode-preview').click();
    await expect(input).toBeHidden();
    await expect(panel.locator('h1')).toContainText('Review habits');
    await expect(panel.getByText('Keep commits small')).toBeVisible();

    // …and the value survives a reload (the panel reads back on mount).
    await page.reload();
    const reloaded = page.getByTestId('user-instructions-input');
    await expect(reloaded).toHaveValue(markdown);

    // Past the byte cap the counter flags the draft and Save refuses — the
    // server would reject the write with a 400.
    await reloaded.fill('x'.repeat(MAX_BYTES + 1));
    await expect(count).toHaveText(`65,537 / 65,536 bytes`);
    await expect(save).toBeDisabled();
    await expect(panel.getByText('Over the limit — trim the draft before saving.')).toBeVisible();

    // Clearing while dirty asks for confirmation before discarding the draft.
    await clear.click();
    await page.getByRole('button', { name: 'Clear instructions' }).click();
    await expect(panel.getByText('Cleared your instructions.')).toBeVisible();
    await expect(page.getByTestId('user-instructions-input')).toHaveValue('');
    await expect(clear).toBeDisabled();

    // Whitespace-only save also clears the row on the server.
    await reloaded.fill('Temporary rule');
    await save.click();
    await expect(panel.getByText('Saved your instructions.')).toBeVisible();
    await reloaded.fill('   \n\t ');
    await expect(save).toBeEnabled();
    await save.click();
    await expect(panel.getByText('Cleared your instructions.')).toBeVisible();

    const cleared = (await (
      await fetch(`${weaver.baseUrl}/api/preferences/instructions/get`, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: '{}',
      })
    ).json()) as { instructions: string; updated_at: string | null };
    expect(cleared.instructions).toBe('');
    expect(cleared.updated_at).toBeNull();
  });

  test('failed load keeps the editor read-only until Retry succeeds', async ({ page, weaver }) => {
    let fail = true;
    await page.route('**/api/preferences/instructions/get', async (route) => {
      if (fail) {
        await route.fulfill({
          status: 500,
          contentType: 'application/json',
          body: JSON.stringify({ error: 'simulated outage' }),
        });
      } else {
        await route.continue();
      }
    });

    await page.goto(`${weaver.baseUrl}/settings?tab=instructions`);
    await expect(page.getByTestId('user-instructions-input')).toBeDisabled();
    await expect(page.getByTestId('user-instructions-save')).toBeDisabled();
    await expect(page.getByTestId('user-instructions-clear')).toBeDisabled();
    const retry = page.getByTestId('user-instructions-retry');
    await expect(retry).toBeVisible();

    fail = false;
    await retry.click();
    await expect(page.getByTestId('user-instructions-input')).toBeEnabled();
    await expect(page.getByTestId('user-instructions-byte-count')).toHaveText('0 / 65,536 bytes');
  });
});
