import { test, expect } from '../fixtures/weaver';
import type { Page } from '@playwright/test';

// The unified document review surface (feature spec §8, acceptance journey
// #9): text selection anchors a comment, quick-send takes a lone comment to
// the agent at once, words join the open review once one exists, a vanished
// quote drops to the stale section, and selecting replacement text re-anchors
// it. The same envelope, tray, note history, and delivery model as the
// change-set workspace drive it all.

const DOC = [
  '# Design notes',
  '',
  'We keep the markdown representation as the default, and layer',
  'collaborative editing on top of it.',
  '',
  '## Open questions',
  '',
  '- Should comments wait for one explicit review submission?',
  '- How do anchors survive an edit elsewhere in the document?',
  '',
].join('\n');

interface ReviewThreadDto {
  id: number;
  kind: string;
  body: string;
  is_stale: boolean;
  resolved: boolean;
  round_id: number | null;
  round_number: number | null;
}

interface ReviewDto {
  id: number;
  revision: number;
  pending_count: number;
  pending_note: string;
  threads: ReviewThreadDto[];
  rounds: Array<{
    id: number;
    round_number: number;
    message: string;
    delivery_state: string;
  }>;
}

async function selectPhrase(page: Page, phrase: string) {
  await page.evaluate((needle) => {
    const body = document.querySelector('.markdown-body') as HTMLElement;
    const walker = document.createTreeWalker(body, NodeFilter.SHOW_TEXT);
    let node: Text | null = null;
    let index = -1;
    for (let current = walker.nextNode(); current; current = walker.nextNode()) {
      const at = (current as Text).data.indexOf(needle);
      if (at !== -1) {
        node = current as Text;
        index = at;
        break;
      }
    }
    if (!node) throw new Error(`phrase not found: ${needle}`);
    // Center the phrase first: the selection button positions itself just
    // under the selection, and a phrase at the very top of the scroller
    // would place that button under the sticky session tabs.
    node.parentElement?.scrollIntoView({ block: 'center' });
    const range = document.createRange();
    range.setStart(node, index);
    range.setEnd(node, index + needle.length);
    const selection = window.getSelection()!;
    selection.removeAllRanges();
    selection.addRange(range);
    document.dispatchEvent(new Event('selectionchange'));
    body.dispatchEvent(new MouseEvent('mouseup', { bubbles: true }));
  }, phrase);
}

test.describe('document review', () => {
  test('quick-sends a lone comment, then joins the review once words are pending', async ({
    page,
    weaver,
  }) => {
    const session = await weaver.seedSession({ goal: 'send a comment', name: 'send-comment' });
    await weaver.writeArtifact(session, 'design', DOC, { title: 'Design notes' });
    await page.goto(`${weaver.baseUrl}/s/${session.id}/artifacts/design`);
    await expect(page.locator('.markdown-body h1')).toContainText('Design notes');

    // No review in progress: the composer offers send-at-once.
    await selectPhrase(page, 'collaborative editing');
    await page.getByTestId('review-selection-button').click();
    const composer = page.getByTestId('review-comment-composer');
    await composer.locator('textarea').fill('Name the editor.');
    const sent = page.waitForResponse(
      (response) =>
        response.request().method() === 'POST' &&
        new URL(response.url()).pathname === '/api/reviews/send',
    );
    await composer.getByRole('button', { name: 'Comment', exact: true }).click();
    expect((await sent).ok()).toBe(true);
    await expect(composer).toHaveCount(0);

    // The send froze a round of its own and delivered it to the session.
    const readReview = async () =>
      (
        (await (
          await page.request.post(`${weaver.baseUrl}/api/reviews/list`, {
            data: {
              subject_kind: 'artifact',
              subject_key: 'design',
              session: session.id,
            },
          })
        ).json()) as ReviewDto[]
      )[0];
    await expect.poll(async () => (await readReview())?.rounds[0]?.delivery_state).toBe('delivered');
    const sent1 = await readReview();
    expect(sent1.threads.map((thread) => thread.body)).toEqual(['Name the editor.']);
    expect(sent1.pending_count).toBe(0);
    expect(sent1.rounds[0].message).toContain('"collaborative editing"');
    expect(sent1.rounds[0].message).toContain('Name the editor.');

    // Still no pending words, so a fresh selection can go at once — or start
    // a review and keep the words pending instead.
    await selectPhrase(page, 'How do anchors survive');
    await page.getByTestId('review-selection-button').click();
    await composer.locator('textarea').fill('Keep this pending.');
    await composer.getByRole('button', { name: 'Start a review' }).click();
    await expect(page.getByTestId('review-tray-pending')).toContainText('1 pending');

    // Once words are pending the review is in progress: send-at-once is
    // refused and the composer only offers joining the open review.
    await selectPhrase(page, 'markdown representation');
    await page.getByTestId('review-selection-button').click();
    await expect(composer.getByRole('button', { name: 'Comment', exact: true })).toHaveCount(0);
    await expect(composer.getByRole('button', { name: 'Add to review' })).toBeVisible();
  });

  test('drafts, edits, conflicts, and one coherent round trip with a stale re-anchor', async ({
    page,
    weaver,
  }) => {
    const session = await weaver.seedSession({
      goal: 'review lifecycle',
      name: 'review-lifecycle',
    });
    await weaver.writeArtifact(session, 'design', DOC, {
      title: 'Design notes',
    });
    await page.goto(`${weaver.baseUrl}/s/${session.id}/artifacts/design`);
    const article = page.locator('.markdown-body');
    await expect(article.locator('h1')).toContainText('Design notes');
    const tray = page.getByTestId('review-submission-tray');

    const readReview = async () =>
      (
        (await (
          await page.request.post(`${weaver.baseUrl}/api/reviews/list`, {
            data: {
              subject_kind: 'artifact',
              subject_key: 'design',
              session: session.id,
            },
          })
        ).json()) as ReviewDto[]
      )[0];

    // A real keyboard selection anchors the first comment.
    await article.focus();
    for (let index = 0; index < 6; index += 1) {
      await page.keyboard.press('Shift+ArrowRight');
    }
    await page.getByTestId('review-selection-button').click();
    const composer = page.getByTestId('review-comment-composer');
    await expect(composer.locator('textarea')).toBeFocused();
    await composer.locator('textarea').fill('Keep the document title aligned with the review.');
    const firstComment = page.waitForResponse(
      (response) =>
        response.request().method() === 'POST' &&
        new URL(response.url()).pathname === '/api/reviews/comments/create',
    );
    await composer.getByRole('button', { name: 'Start a review' }).click();
    await firstComment;

    // A second anchored word joins the very same draft from the API side.
    const initialDraft = await readReview();
    const secondComment = await page.request.post(
      `${weaver.baseUrl}/api/reviews/comments/create`,
      {
        data: {
          id: initialDraft.id,
          expected_revision: initialDraft.revision,
          subject_version: '1',
          anchor: {
            kind: 'document',
            quote: 'How do anchors survive',
            prefix: '- ',
            suffix: ' an edit elsewhere in the document?',
            block_index: 3,
          },
          body: 'Explain the captured context used during drift.',
        },
      },
    );
    expect(secondComment.ok()).toBeTruthy();
    // Pending drafts are SSE-private: the page learns the API-side word on
    // its next snapshot — a window focus re-snapshots without a reload.
    await page.evaluate(() => window.dispatchEvent(new Event('focus')));
    await expect(tray.getByTestId('review-tray-pending')).toContainText('2 pending');

    // The second comment's body is editable while its words are still ours.
    const draft = await readReview();
    const anchored = draft.threads.find((thread) =>
      thread.body.startsWith('Explain the captured'),
    )!;
    const anchoredCard = page.getByTestId(`review-thread-${anchored.id}`);
    await expect(anchoredCard).toBeVisible();
    await anchoredCard.getByRole('button', { name: 'Edit' }).click();
    await anchoredCard.getByTestId(`review-thread-${anchored.id}-edit`).fill(
      'Explain prefix and suffix recovery.',
    );
    await anchoredCard.getByRole('button', { name: 'Save' }).click();
    await expect(anchoredCard).toContainText('Explain prefix and suffix recovery.');

    // Deleting the first pending comment is a confirmed, visible action.
    const titleThread = draft.threads.find((thread) =>
      thread.body.startsWith('Keep the document title'),
    )!;
    const titleCard = page.getByTestId(`review-thread-${titleThread.id}`);
    await titleCard.getByRole('button', { name: 'Delete' }).click();
    await titleCard.getByRole('button', { name: 'Delete comment' }).click();
    await expect(page.getByTestId(`review-thread-${titleThread.id}`)).toHaveCount(0);
    await expect(tray.getByTestId('review-tray-pending')).toContainText('1 pending');

    // The single overall-note composer autosaves as pending words.
    const note = page.getByTestId('review-note-composer');
    const initialSave = page.waitForResponse(
      (response) =>
        response.ok() &&
        response.request().method() === 'POST' &&
        new URL(response.url()).pathname === '/api/reviews/update_note',
    );
    await note.fill('Initial overall guidance.');
    await note.blur();
    await initialSave;
    await expect(tray.getByTestId('review-tray-pending')).toContainText('2 pending');

    // Everything drafted survives a reload: pending words are durable.
    await page.reload();
    await expect(page.getByTestId('review-note-composer')).toHaveValue(
      'Initial overall guidance.',
    );
    await expect(
      page.getByTestId(`review-thread-${anchored.id}`),
    ).toContainText('Explain prefix and suffix recovery.');

    // A concurrent note edit elsewhere bumps the revision: the composer's
    // next save hits the 409, surfaces the latest state, and keeps every
    // typed word standing — then retries against the fresh revision.
    const beforeConflict = await readReview();
    const external = await page.request.post(`${weaver.baseUrl}/api/reviews/update_note`, {
      data: {
        id: beforeConflict.id,
        expected_revision: beforeConflict.revision,
        note: 'Newer server-side guidance.',
      },
    });
    expect(external.ok()).toBeTruthy();
    const conflict = page.waitForResponse(
      (response) =>
        response.status() === 409 &&
        new URL(response.url()).pathname === '/api/reviews/update_note',
    );
    await note.fill('Conflicting stale guidance.');
    await note.blur();
    await conflict;
    await expect(page.getByTestId('review-tray-error')).toContainText(
      'Someone else changed this review first',
    );
    await expect(note).toHaveValue('Conflicting stale guidance.');
    await expect
      .poll(async () => (await readReview()).pending_note)
      .toBe('Conflicting stale guidance.');

    // Editing the document so the quote vanishes orphans the comment into
    // the clearly labeled stale section — never deleted, never hidden.
    const revised = DOC.replace('How do anchors survive', 'How can anchors survive');
    await weaver.writeArtifact(session, 'design', revised, {
      title: 'Design notes',
    });
    await expect(article).toContainText('How can anchors survive');
    await expect(page.getByTestId('review-stale-anchors')).toContainText(
      'Explain prefix and suffix recovery.',
    );
    await expect(anchoredCard.getByTestId(`review-thread-${anchored.id}-stale`)).toBeVisible();

    // Re-anchoring is by selecting replacement text: the badge clears the
    // moment the new anchor lands on current content.
    await anchoredCard.getByTestId(`review-thread-${anchored.id}-reanchor`).click();
    await selectPhrase(page, 'How can anchors survive');
    await page.getByTestId('review-selection-button').click();
    await expect(page.getByTestId('review-stale-anchors')).toHaveCount(0);
    await expect(anchoredCard.getByTestId(`review-thread-${anchored.id}-stale`)).toHaveCount(0);
    await expect(anchoredCard).toContainText('How can anchors survive');

    // One submit freezes and delivers the whole pending set as one round.
    await page.getByTestId('review-tray-preview-toggle').click();
    const preview = page.getByTestId('review-tray-preview');
    await expect(preview).toContainText('Code review round 1 on document');
    await expect(preview).toContainText('Conflicting stale guidance.');
    await expect(preview).toContainText('Explain prefix and suffix recovery.');
    await page.getByTestId('review-tray-submit').click();
    await expect(tray.getByTestId('review-tray-pending-0')).toBeVisible();
    await expect(page.getByTestId('review-note-composer')).toHaveValue('');
    await expect
      .poll(async () => (await readReview()).rounds[0]?.delivery_state)
      .toBe('delivered');
    const submitted = await readReview();
    expect(submitted.rounds).toHaveLength(1);
    expect(submitted.pending_count).toBe(0);
    expect(submitted.rounds[0].message).toContain('Conflicting stale guidance.');
    expect(submitted.rounds[0].message).toContain('Explain prefix and suffix recovery.');
    // The delivered note renders at the top of the surface as its own thread.
    const noteThread = submitted.threads.find((thread) => thread.kind === 'overall')!;
    await expect(page.getByTestId(`review-thread-${noteThread.id}`)).toBeVisible();
  });

  test('a long popped document keeps its place and its in-flight drafts', async ({
    page,
    weaver,
  }) => {
    const session = await weaver.seedSession({
      goal: 'pop review',
      name: 'review-pop',
    });
    const sections = Array.from(
      { length: 180 },
      (_, index) =>
        `## Section ${index}\n\nLong review body ${index}: context remains readable while scrolling.\n`,
    );
    const longDoc =
      `# Long design\n\n${sections.join('\n')}\n` +
      'Final review target at the end. Continue in artifact:other\n';
    await weaver.writeArtifact(session, 'design', longDoc, {
      title: 'Long design',
    });
    await weaver.writeArtifact(session, 'other', '# Other artifact\n', {
      title: 'Other artifact',
    });
    await page.goto(`${weaver.baseUrl}/s/${session.id}/artifacts/design`);

    // The single overall-note composer autosaves its words as pending words,
    // so they live on the envelope and survive any layout swap.
    const noteSave = page.waitForResponse(
      (response) =>
        response.ok() &&
        response.request().method() === 'POST' &&
        new URL(response.url()).pathname === '/api/reviews/update_note',
    );
    await page.getByTestId('review-note-composer').fill('Overall feedback survives the swap.');
    await page.getByTestId('review-note-composer').blur();
    await noteSave;

    // Claim a reading position at the very end of the long document.
    const scroller = page.getByTestId('artifact-scroll');
    await expect(page.getByText('Final review target at the end.')).toBeVisible();
    await scroller.evaluate((element) => {
      element.scrollTop = element.scrollHeight;
      element.dispatchEvent(new Event('scroll'));
    });
    const before = await scroller.evaluate((element) => ({
      top: element.scrollTop,
      max: element.scrollHeight - element.clientHeight,
    }));
    expect(before.max).toBeGreaterThan(4_000);
    expect(before.top).toBeGreaterThan(before.max * 0.9);

    // Pop out: the artifact rail appears beside the terminal, the reading
    // position is restored in the remounted surface, and the pending note
    // is right where the reviewer left it.
    await page.getByTestId('artifact-pop').click();
    await expect(page.getByTestId('artifact-pop')).toContainText('Dock');
    await expect(page.getByTestId('artifact-rail-close')).toBeVisible();
    await expect
      .poll(() => page.getByTestId('artifact-scroll').evaluate((element) => element.scrollTop))
      .toBeGreaterThan(before.max * 0.75);
    await expect(page.getByTestId('review-note-composer')).toHaveValue(
      'Overall feedback survives the swap.',
    );

    // Dock back: same surface, same place, same words.
    await page.getByTestId('artifact-pop').click();
    await expect(page.getByTestId('artifact-pop')).toContainText('Split');
    await expect
      .poll(() => page.getByTestId('artifact-scroll').evaluate((element) => element.scrollTop))
      .toBeGreaterThan(before.max * 0.7);
    await expect(page.getByTestId('review-note-composer')).toHaveValue(
      'Overall feedback survives the swap.',
    );
    await expect(page.getByText('Final review target')).toBeInViewport();

    // A pending selection comment with typed words blocks the next swap —
    // typed words are never dropped to make room for a layout change.
    await selectPhrase(page, 'Final review target at the end.');
    await page.getByTestId('review-selection-button').click();
    const pendingComposer = page.getByTestId('review-comment-composer');
    const pendingText = pendingComposer.locator('textarea');
    await pendingText.fill('Keep this local composer text.');
    await page.getByTestId('artifact-pop').click();
    await expect(pendingComposer.getByRole('alert')).toContainText(
      'Add or cancel this pending comment before changing the layout',
    );
    await expect(pendingText).toBeFocused();
    // The swap was refused: the surface is still docked, words intact.
    await expect(page.getByTestId('artifact-pop')).toContainText('Split');

    // Discarding the draft unblocks the pop; the note and the reading
    // position both survive the remount again.
    await pendingComposer.getByRole('button', { name: 'Cancel' }).click();
    await pendingComposer.getByRole('button', { name: 'Discard' }).click();
    await page.getByTestId('artifact-pop').click();
    await expect(page.getByTestId('artifact-pop')).toContainText('Dock');
    await expect(page.getByTestId('review-note-composer')).toHaveValue(
      'Overall feedback survives the swap.',
    );

    // Artifact links keep routing within the warm session page.
    const artifactLink = page.getByRole('link', { name: 'artifact:other' });
    await artifactLink.click();
    await expect(page).toHaveURL(`${weaver.baseUrl}/s/${session.id}/artifacts/other`);
    await expect(page.locator('.markdown-body h1')).toContainText('Other artifact');
    await page.goBack();
    await expect(page).toHaveURL(`${weaver.baseUrl}/s/${session.id}/artifacts/design`);
    await expect(page.locator('.markdown-body h1')).toContainText('Long design');
  });
});
