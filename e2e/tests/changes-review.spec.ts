import { execFileSync } from 'child_process';
import { createHash } from 'crypto';
import { rmSync, writeFileSync } from 'fs';
import { join } from 'path';
import { test, expect } from '../fixtures/weaver';
import type { Page } from '@playwright/test';

// The change-set review workspace, proven end-to-end against a real loom:
// acceptance journeys 1–8 and 10 of the code review surface spec — the round
// trip, follow-up rounds, resolution, staleness remedies, the one-draft
// scope model, peer conflicts, live freshness, scale/highlighting, and the
// Commits tab's scoped review deep links.

function git(workDir: string, ...args: string[]): string {
  return execFileSync('git', ['-C', workDir, ...args], { encoding: 'utf8' }).trim();
}

function writeFile(workDir: string, rel: string, content: string) {
  writeFileSync(join(workDir, rel), content);
}

/** URL-safe base64 of the repo-relative path bytes — the file's wire identity. */
function pathBytes(rel: string): string {
  return Buffer.from(rel, 'utf8').toString('base64url');
}

/** Hex SHA-256 of the `\n`-joined selected lines, as the server re-verifies. */
function linesHash(lines: string[]): string {
  return createHash('sha256').update(lines.join('\n')).digest('hex');
}

interface ReplyDto {
  id: number;
  author_role: string;
  body: string;
}

interface ThreadDto {
  id: number;
  kind: string;
  body: string;
  is_stale: boolean;
  resolved: boolean;
  round_id: number | null;
  round_number: number | null;
  replies: ReplyDto[];
}

interface RoundDto {
  round_number: number;
  message: string;
  delivery_state: string;
}

interface ReviewDto {
  id: number;
  revision: number;
  pending_count: number;
  pending_note: string;
  threads: ThreadDto[];
  rounds: RoundDto[];
}

async function readChangesReview(
  page: Page,
  baseUrl: string,
  sessionId: string,
): Promise<ReviewDto | undefined> {
  const res = await page.request.post(`${baseUrl}/api/reviews/list`, {
    data: { subject_kind: 'changes', subject_key: 'changes', session: sessionId },
  });
  const reviews = (await res.json()) as ReviewDto[];
  return reviews[0];
}

interface ApiComment {
  path: string;
  side: 'old' | 'new';
  start: number;
  end: number;
  lines: string[];
  body: string;
}

async function apiAddComment(
  page: Page,
  baseUrl: string,
  reviewId: number,
  revision: number,
  comment: ApiComment,
): Promise<ReviewDto> {
  const res = await page.request.post(`${baseUrl}/api/reviews/comments/create`, {
    data: {
      id: reviewId,
      expected_revision: revision,
      anchor: {
        kind: 'change',
        scope: { kind: 'all' },
        path_bytes: pathBytes(comment.path),
        side: comment.side,
        start_line: comment.start,
        end_line: comment.end,
        expected_text_hash: linesHash(comment.lines),
      },
      body: comment.body,
    },
  });
  if (!res.ok()) throw new Error(`comment create failed: ${res.status()}`);
  return (await res.json()) as ReviewDto;
}

async function apiSubmit(
  page: Page,
  baseUrl: string,
  reviewId: number,
  revision: number,
): Promise<ReviewDto> {
  const res = await page.request.post(`${baseUrl}/api/reviews/submit`, {
    data: { id: reviewId, expected_revision: revision },
  });
  if (!res.ok()) throw new Error(`submit failed: ${res.status()}`);
  return (await res.json()) as ReviewDto;
}

/** Open a composer through the per-line '+' control and type into it. */
async function openComposer(page: Page, line: number, text: string) {
  await page.getByTestId(`diff-add-new-line-${line}`).click();
  const composer = page.getByTestId('review-line-composer');
  await composer.locator('textarea').fill(text);
  return composer;
}

test.describe('code review workspace', () => {
  test('journey 1 — round trip: two composers, one note, one exact delivered round', async ({
    page,
    weaver,
  }) => {
    const session = await weaver.seedSession({
      goal: 'review the round trip',
      name: 'cr-round-trip',
    });
    writeFile(session.work_dir, 'review.txt', 'first\nsecond\nthird\n');

    // The legacy /changes deep link still lands on the review surface.
    await page.goto(`${weaver.baseUrl}/s/${session.id}/changes`);
    await expect(page).toHaveURL(new RegExp(`/s/${session.id}/review`));
    await expect(page.getByTestId('code-review-panel')).toBeVisible();
    await expect(page.getByTestId('review-scope-picker')).toHaveValue('all');

    // Split is the default layout; the toggle is an operator preference that
    // survives a reload, applying to every file.
    await expect(page.getByTestId('review-layout-split')).toHaveAttribute('aria-pressed', 'true');
    await page.getByTestId('review-layout-unified').click();
    await expect(page.getByTestId('diff-hunk-table')).toHaveAttribute('data-layout', 'unified');
    await page.reload();
    await expect(page.getByTestId('review-layout-unified')).toHaveAttribute('aria-pressed', 'true');
    await expect(page.getByTestId('diff-hunk-table')).toHaveAttribute('data-layout', 'unified');
    await page.getByTestId('review-layout-split').click();
    await expect(page.getByTestId('diff-hunk-table')).toHaveAttribute('data-layout', 'split');

    // One composer on a single line…
    await openComposer(page, 1, 'Explain why this line belongs here.');
    const composers = page.getByTestId('review-line-composer');
    await expect(composers).toHaveCount(1);

    // …and a second on a dragged range: both stay open, each pinned to its
    // own anchor and holding its own text — never moved or co-opted.
    const gutter2 = page.getByTestId('diff-gutter-new-2');
    const gutter3 = page.getByTestId('diff-gutter-new-3');
    const box2 = await gutter2.boundingBox();
    const box3 = await gutter3.boundingBox();
    expect(box2).not.toBeNull();
    expect(box3).not.toBeNull();
    await page.mouse.move(box2!.x + box2!.width / 2, box2!.y + box2!.height / 2);
    await page.mouse.down();
    await page.mouse.move(box3!.x + box3!.width / 2, box3!.y + box3!.height / 2);
    await page.mouse.up();
    await expect(composers).toHaveCount(2);
    await expect(composers.nth(0).locator('textarea')).toHaveValue(
      'Explain why this line belongs here.',
    );
    await composers.nth(1).locator('textarea').fill('This range needs a broader explanation.');
    await expect(composers.nth(0).locator('textarea')).toHaveValue(
      'Explain why this line belongs here.',
    );

    // Unsaved composer words are not pending words: the submit control
    // carries a visible warning naming how many would be left out.
    await expect(page.getByTestId('review-tray-unsaved-warning')).toContainText(
      '2 open composers hold unsaved text',
    );

    // Save both; the warning retires and the tray counts the pending words.
    await composers.nth(0).getByTestId('review-composer-save').click();
    await expect(composers).toHaveCount(1);
    await composers.nth(0).getByTestId('review-composer-save').click();
    await expect(composers).toHaveCount(0);
    await expect(page.getByTestId('review-tray-unsaved-warning')).toHaveCount(0);
    const tray = page.getByTestId('review-submission-tray');
    await expect(tray.getByTestId('review-tray-pending')).toContainText('2 pending');

    // The overall note lives in the tray; the preview shows the exact
    // server-rendered message a submit would deliver.
    const note = page.getByTestId('review-note-composer');
    const noteSave = page.waitForResponse(
      (response) =>
        response.ok() &&
        response.request().method() === 'POST' &&
        new URL(response.url()).pathname === '/api/reviews/update_note',
    );
    await note.fill('Overall: the framing is strong; two line comments follow.');
    await note.blur();
    await noteSave;
    await page.getByTestId('review-tray-preview-toggle').click();
    const preview = page.getByTestId('review-tray-preview');
    await expect(preview).toContainText('Code review round 1 on changes');
    await expect(preview).toContainText('Overall note [id #');
    await expect(preview).toContainText('Overall: the framing is strong; two line comments follow.');
    await expect(preview).toContainText('review.txt:1 (new) [id #');
    await expect(preview).toContainText('review.txt:2-3 (new) [id #');
    await expect(preview).toContainText('Explain why this line belongs here.');
    await expect(preview).toContainText('This range needs a broader explanation.');

    // Submit: the tray rests at zero pending, the note composer clears…
    await page.getByTestId('review-tray-submit').click();
    await expect(tray.getByTestId('review-tray-pending-0')).toBeVisible();
    await expect(note).toHaveValue('');

    // …and the agent receives exactly one compact round message with the
    // numbered comments, their locations and ids, and the note.
    const read = () => readChangesReview(page, weaver.baseUrl, session.id);
    await expect
      .poll(async () => (await read())?.rounds[0]?.delivery_state, { timeout: 20_000 })
      .toBe('delivered');
    const review = (await read())!;
    expect(review.rounds).toHaveLength(1);
    expect(review.pending_count).toBe(0);
    const message = review.rounds[0].message;
    expect(message).toContain('1. review.txt:1 (new) [id #');
    expect(message).toContain('2. review.txt:2-3 (new) [id #');
    expect(message).toContain('Explain why this line belongs here.');
    expect(message).toContain('This range needs a broader explanation.');
    expect(message).toContain('Overall: the framing is strong; two line comments follow.');

    // The delivered note shows at the top of the review surface as its own
    // thread, in delivery order.
    const noteThread = review.threads.find((thread) => thread.kind === 'overall')!;
    expect(noteThread.round_number).toBe(1);
    const history = page.getByTestId('review-note-history');
    await expect(history).toContainText('Overall: the framing is strong; two line comments follow.');
    await expect(page.getByTestId(`review-thread-${noteThread.id}`)).toBeVisible();
  });

  test('journey 2 — follow-up round groups new words, note history grows, no-change resubmits deliver nothing', async ({
    page,
    weaver,
  }) => {
    const session = await weaver.seedSession({
      goal: 'follow up on the review',
      name: 'cr-follow-up',
    });
    writeFile(session.work_dir, 'review.txt', 'first\nsecond\nthird\n');

    // Round 1 over the API: one anchored comment plus a note, delivered.
    const created = await page.request.post(`${weaver.baseUrl}/api/reviews/create`, {
      data: { session: session.id, subject_kind: 'changes', subject_key: 'changes' },
    });
    expect(created.ok()).toBe(true);
    let review = (await created.json()) as ReviewDto;
    const noted = await page.request.post(`${weaver.baseUrl}/api/reviews/update_note`, {
      data: { id: review.id, expected_revision: review.revision, note: 'First round note.' },
    });
    expect(noted.ok()).toBe(true);
    review = (await noted.json()) as ReviewDto;
    review = await apiAddComment(page, weaver.baseUrl, review.id, review.revision, {
      path: 'review.txt',
      side: 'new',
      start: 1,
      end: 1,
      lines: ['first'],
      body: 'Round one words.',
    });
    review = await apiSubmit(page, weaver.baseUrl, review.id, review.revision);
    const firstThreadId = review.threads.find((thread) => thread.kind === 'change')!.id;

    // The agent answers the delivered thread.
    await weaver.agentReply(
      session,
      review.id,
      firstThreadId,
      'Agent: handled the first comment already.',
    );

    // Open the review pane: the session's answer is already there.
    await page.goto(`${weaver.baseUrl}/s/${session.id}/review`);
    const card = page.getByTestId(`review-thread-${firstThreadId}`);
    await expect(card).toContainText('Agent: handled the first comment already.');

    // Follow-up words: another comment and a fresh note queue as pending.
    const composer = await openComposer(page, 2, 'Follow-up: also cover the second line.');
    await composer.getByTestId('review-composer-save').click();
    await expect(composer).toHaveCount(0);
    const note = page.getByTestId('review-note-composer');
    const noteSave = page.waitForResponse(
      (response) =>
        response.ok() &&
        response.request().method() === 'POST' &&
        new URL(response.url()).pathname === '/api/reviews/update_note',
    );
    await note.fill('Second round overall note.');
    await note.blur();
    await noteSave;
    const tray = page.getByTestId('review-submission-tray');
    await expect(tray.getByTestId('review-tray-pending')).toContainText('2 pending');

    // One submit freezes both as a single follow-up round on the envelope.
    await page.getByTestId('review-tray-submit').click();
    await expect(tray.getByTestId('review-tray-pending-0')).toBeVisible();
    const read = () => readChangesReview(page, weaver.baseUrl, session.id);
    await expect
      .poll(async () => (await read())?.rounds.length, { timeout: 20_000 })
      .toBe(2);
    await expect
      .poll(async () => (await read())?.rounds[1]?.delivery_state, { timeout: 20_000 })
      .toBe('delivered');
    const after = (await read())!;
    expect(after.rounds[1].message).toContain('Follow-up: also cover the second line.');
    expect(after.rounds[1].message).toContain('Second round overall note.');
    // The follow-up groups the reviewer's reply under its thread, and never
    // re-delivers round one's frozen words.
    expect(after.rounds[1].message).not.toContain('Round one words.');

    // The note history at the top now shows both notes in delivery order.
    const noteThreads = after.threads
      .filter((thread) => thread.kind === 'overall')
      .sort((a, b) => (a.round_number ?? 0) - (b.round_number ?? 0));
    expect(noteThreads.map((thread) => thread.round_number)).toEqual([1, 2]);
    const history = page.getByTestId('review-note-history');
    await expect(history).toContainText('First round note.');
    await expect(history).toContainText('Second round overall note.');

    // A wayfinding jump unfolds and centers even a note the person folded
    // by hand — the jump never lands on a hidden target.
    const foldedNoteId = noteThreads[1].id;
    await page.getByTestId(`review-thread-${foldedNoteId}-close`).click();
    await expect(page.getByTestId(`review-note-${foldedNoteId}-collapsed`)).toBeVisible();
    const pill = page.getByTestId('review-wayfinding-count');
    // Two delivered notes plus two delivered, unresolved comments.
    await expect(pill).toHaveText('1 / 4');
    await page.getByTestId('review-wayfinding-next').click();
    await expect(pill).toHaveText('2 / 4');
    await expect(page.getByTestId(`review-note-${foldedNoteId}-collapsed`)).toHaveCount(0);
    await expect(page.getByTestId(`review-thread-${foldedNoteId}`)).toBeVisible();

    // A no-change resubmit is a harmless read: nothing new delivers.
    const resubmitted = await apiSubmit(page, weaver.baseUrl, after.id, after.revision);
    expect(resubmitted.rounds).toHaveLength(2);
    await expect(tray.getByTestId('review-tray-pending-0')).toBeVisible();
  });

  test('journey 3 — resolution leaves the count, marks the round, and a reply reopens it unfolded', async ({
    page,
    weaver,
  }) => {
    const session = await weaver.seedSession({
      goal: 'resolve threads',
      name: 'cr-resolution',
    });
    writeFile(session.work_dir, 'review.txt', 'first\nsecond\nthird\n');

    const created = await page.request.post(`${weaver.baseUrl}/api/reviews/create`, {
      data: { session: session.id, subject_kind: 'changes', subject_key: 'changes' },
    });
    let review = (await created.json()) as ReviewDto;
    review = await apiAddComment(page, weaver.baseUrl, review.id, review.revision, {
      path: 'review.txt',
      side: 'new',
      start: 1,
      end: 1,
      lines: ['first'],
      body: 'Settle this one without an answer.',
    });
    review = await apiSubmit(page, weaver.baseUrl, review.id, review.revision);
    const threadId = review.threads.find((thread) => thread.kind === 'change')!.id;

    await page.goto(`${weaver.baseUrl}/s/${session.id}/review`);
    const card = page.getByTestId(`review-thread-${threadId}`);
    await expect(card).toBeVisible();
    const pill = page.getByTestId('review-wayfinding-count');
    await expect(pill).toHaveText('1 / 1');

    // Resolving is instantaneous reviewer judgement: the thread leaves the
    // wayfinding count…
    await card.getByTestId(`review-thread-${threadId}-resolve`).click();
    await expect(page.getByTestId('review-wayfinding-pill')).toHaveCount(0);

    // …and once folded by hand it reads as one resolved count marker.
    await card.getByTestId(`review-thread-${threadId}-close`).click();
    const marker = page.getByTestId(`diff-folded-threads-${threadId}`);
    await expect(marker).toBeVisible();
    await expect(marker).toContainText('resolved');

    // The next round marks it resolved and instructs the agent not to
    // respond to it.
    const composer = await openComposer(page, 2, 'One more change while the first is settled.');
    await composer.getByTestId('review-composer-save').click();
    await page.getByTestId('review-tray-submit').click();
    const read = () => readChangesReview(page, weaver.baseUrl, session.id);
    await expect
      .poll(async () => (await read())?.rounds.length, { timeout: 20_000 })
      .toBe(2);
    await expect
      .poll(async () => (await read())?.rounds[1]?.delivery_state, { timeout: 20_000 })
      .toBe('delivered');
    const roundTwo = (await read())!;
    // The round marks the thread resolved and settles it for the agent.
    expect(roundTwo.rounds[1].message).toContain(
      `Resolved since last round (settled — do not respond): #${threadId}`,
    );
    expect(roundTwo.rounds[1].message).toContain(
      'A thread marked resolved is settled — do not respond to it.',
    );

    // The session's reply reopens the resolved thread — and the reopened
    // card unfolds on its own, never hiding the fresh answer in a marker.
    await weaver.agentReply(
      session,
      roundTwo.id,
      threadId,
      'Agent: one late answer on the settled thread.',
    );
    await expect(card).toContainText('Agent: one late answer on the settled thread.');
    await expect(marker).toHaveCount(0);
    await expect(card.getByTestId(`review-thread-${threadId}-state`)).toHaveText('Delivered');
    await expect(pill).toHaveText('1 / 2');
  });

  test('journey 4 — staleness is flagged, non-blocking, and repairable; unplaceable words still submit', async ({
    page,
    weaver,
  }) => {
    const session = await weaver.seedSession({
      goal: 'drift and repair',
      name: 'cr-staleness',
    });
    const workDir = session.work_dir;
    writeFile(workDir, 'review.txt', 'alpha 1\nbeta 2\ngamma 3\n');

    await page.goto(`${weaver.baseUrl}/s/${session.id}/review`);
    const composer = await openComposer(page, 2, 'This second line worries me.');
    await composer.getByTestId('review-composer-save').click();
    await expect(composer).toHaveCount(0);
    const read = () => readChangesReview(page, weaver.baseUrl, session.id);
    const threadId = ((await read())!).threads.find(
      (thread) => thread.kind === 'change',
    )!.id;
    const card = page.getByTestId(`review-thread-${threadId}`);
    await expect(card).toBeVisible();

    // The anchored line drifts: the comment keeps its place, marked stale.
    writeFile(workDir, 'review.txt', 'alpha 1\nbeta 2 EDITED\ngamma 3\n');
    await page.getByTestId('code-review-refresh').click();
    await expect(card.getByTestId(`review-thread-${threadId}-stale`)).toBeVisible();
    await expect(card).toContainText('This second line worries me.');
    // The tray flags it, but staleness never blocks submission.
    const trayRow = page.getByTestId(`review-tray-manifest-comment-${threadId}`);
    await expect(trayRow).toContainText('Stale — submits as it stands');
    await expect(page.getByTestId('review-tray-submit')).toBeEnabled();

    // Re-anchoring to a fresh range clears the badge immediately.
    await card.getByTestId(`review-thread-${threadId}-reanchor`).click();
    await page.getByTestId('diff-add-new-line-3').click();
    await expect(card.getByTestId(`review-thread-${threadId}-stale`)).toHaveCount(0);

    // Drift again — then a body edit re-accepts the anchor where it sits,
    // because the editor just re-read the range.
    writeFile(workDir, 'review.txt', 'alpha 1\nbeta 2 EDITED\ngamma 3 TOUCHED\n');
    await page.getByTestId('code-review-refresh').click();
    await expect(card.getByTestId(`review-thread-${threadId}-stale`)).toBeVisible();
    await card.getByRole('button', { name: 'Edit' }).click();
    await card.getByTestId(`review-thread-${threadId}-edit`).fill(
      'Edited words with a fresh read of the line.',
    );
    await card.getByRole('button', { name: 'Save' }).click();
    await expect(card.getByTestId(`review-thread-${threadId}-stale`)).toHaveCount(0);
    await expect(card).toContainText('Edited words with a fresh read of the line.');

    // A comment whose file leaves the diff persists in the bottom section —
    // never deleted, never hidden — and still submits.
    writeFile(workDir, 'side.txt', 'side 1\n');
    await page.getByTestId('code-review-refresh').click();
    const sideCard = page.locator(`[data-file-card="${pathBytes('side.txt')}"]`);
    await expect(sideCard).toBeVisible();
    await sideCard.getByTestId('diff-add-new-line-1').click();
    const sideComposer = page.getByTestId('review-line-composer');
    await sideComposer.locator('textarea').fill('Unrelated but important.');
    await sideComposer.getByTestId('review-composer-save').click();
    await expect(sideComposer).toHaveCount(0);
    const sideThreadId = ((await read())!.threads.find((thread) =>
      thread.body.startsWith('Unrelated'),
    ))!.id;

    // A second, still-unsaved composer on the same file: its typed words
    // must stay visible even when the file leaves the diff entirely.
    await sideCard.getByTestId('diff-add-new-line-1').click();
    const lostComposer = page.getByTestId('review-line-composer');
    await lostComposer.locator('textarea').fill('Words still open when the file left.');
    await expect(page.getByTestId('review-tray-unsaved-warning')).toContainText(
      '1 open composer holds unsaved text',
    );

    rmSync(join(workDir, 'side.txt'));
    await page.getByTestId('code-review-refresh').click();
    const bottom = page.getByTestId('review-bottom-outdated');
    await expect(bottom).toBeVisible();
    await expect(bottom).toContainText('Unrelated but important.');
    // The orphaned composer renders in its own visible section beside the
    // outdated one — always seen, closable, never silently lost.
    const lostSection = page.getByTestId('review-bottom-composers');
    await expect(lostSection).toBeVisible();
    await expect(lostSection.getByTestId('review-composer-textarea')).toHaveValue(
      'Words still open when the file left.',
    );
    await lostSection
      .getByTestId('review-line-composer')
      .getByRole('button', { name: 'Close' })
      .click();
    await lostSection
      .getByTestId('review-line-composer')
      .getByRole('button', { name: 'Discard' })
      .click();
    await expect(page.getByTestId('review-bottom-composers')).toHaveCount(0);
    await expect(page.getByTestId('review-tray-unsaved-warning')).toHaveCount(0);

    // The stale-cleared word and the unplaceable word both submit.
    await page.getByTestId('review-tray-submit').click();
    await expect
      .poll(async () => (await read())?.rounds[0]?.delivery_state, { timeout: 20_000 })
      .toBe('delivered');
    const delivered = (await read())!;
    expect(delivered.rounds[0].message).toContain('Edited words with a fresh read of the line.');
    expect(delivered.rounds[0].message).toContain('Unrelated but important.');
  });

  test('journeys 5+10 — commit-scoped words compose onto the one draft from the Commits tab', async ({
    page,
    weaver,
  }) => {
    const session = await weaver.seedSession({
      goal: 'one draft across scopes',
      name: 'cr-scopes',
    });
    const workDir = session.work_dir;
    writeFile(workDir, 'part.txt', 'part one 1\npart one 2\n');
    git(workDir, 'add', '.');
    git(workDir, 'commit', '-m', 'add part one', '-m', 'The first half of the module.');
    writeFile(workDir, 'part.txt', 'part one 1\npart one 2\npart two 3\n');
    git(workDir, 'add', '.');
    git(workDir, 'commit', '-m', 'add part two', '-m', 'The second half of the module.');
    const headSha = git(workDir, 'rev-parse', 'HEAD');

    // The Commits tab lists the branch's own commits over the merge-base,
    // unfolds the full message, and deep-links a scoped review.
    await page.goto(`${weaver.baseUrl}/s/${session.id}/commits`);
    const commits = (await (
      await page.request.post(`${weaver.baseUrl}/api/sessions/commits`, {
        data: { session: session.id },
      })
    ).json()) as { commits: Array<{ sha: string; short_sha: string; subject: string }> };
    expect(commits.commits).toHaveLength(2);
    const head = commits.commits.find((commit) => commit.sha === headSha)!;
    await expect(page.getByTestId(`commit-row-${head.short_sha}`)).toBeVisible();
    await page.getByTestId(`commit-expand-${head.short_sha}`).click();
    await expect(page.getByTestId(`commit-body-${head.short_sha}`)).toContainText(
      'The second half of the module.',
    );
    await page.getByTestId(`commit-review-${head.short_sha}`).click();
    await expect(page).toHaveURL(
      new RegExp(`/s/${session.id}/review\\?scope=commit(?:%3A|:)${headSha}`),
    );
    await expect(page.getByTestId('review-scope-banner')).toContainText(
      `Reviewing commit ${headSha.slice(0, 8)}`,
    );

    // A word drafted in this commit's scope stays in the commit's own lens…
    const composer = await openComposer(page, 3, 'This new line belongs to this commit alone.');
    await composer.getByTestId('review-composer-save').click();
    await expect(composer).toHaveCount(0);
    const read = () => readChangesReview(page, weaver.baseUrl, session.id);
    const commitThread = ((await read())!.threads.find((thread) =>
      thread.body.startsWith('This new line'),
    ))!;
    await expect(page.getByTestId(`review-thread-${commitThread.id}`)).toBeVisible();

    // …and shows on those same lines from the all-changes lens too.
    await page.getByTestId('review-scope-return-all').click();
    await expect(page.getByTestId('review-scope-banner')).toHaveCount(0);
    await expect(page.getByTestId(`review-thread-${commitThread.id}`)).toContainText(
      'This new line belongs to this commit alone.',
    );
    await expect(page.getByTestId('diff-gutter-new-3')).toBeVisible();

    // Draft a second comment in all-changes…
    const secondComposer = await openComposer(page, 1, 'From the all-changes lens.');
    await secondComposer.getByTestId('review-composer-save').click();
    await expect(secondComposer).toHaveCount(0);

    // …then type the note while looking at the commit lens again: the note
    // and both comments compose onto ONE draft in the same tray.
    await page
      .getByTestId('review-scope-picker')
      .selectOption(`commit:${headSha}`);
    const note = page.getByTestId('review-note-composer');
    const noteSave = page.waitForResponse(
      (response) =>
        response.ok() &&
        response.request().method() === 'POST' &&
        new URL(response.url()).pathname === '/api/reviews/update_note',
    );
    await note.fill('A note drafted in the commit lens.');
    await note.blur();
    await noteSave;
    await page.getByTestId('review-scope-picker').selectOption('all');
    const tray = page.getByTestId('review-submission-tray');
    await expect(tray.getByTestId('review-tray-pending')).toContainText('3 pending');
    await expect(page.getByTestId('review-note-composer')).toHaveValue(
      'A note drafted in the commit lens.',
    );

    // One submit — from whichever scope — carries every pending word.
    await page.getByTestId('review-tray-submit').click();
    await expect
      .poll(async () => (await read())?.rounds[0]?.delivery_state, { timeout: 20_000 })
      .toBe('delivered');
    const delivered = (await read())!;
    expect(delivered.rounds).toHaveLength(1);
    expect(delivered.rounds[0].message).toContain('This new line belongs to this commit alone.');
    expect(delivered.rounds[0].message).toContain('From the all-changes lens.');
    expect(delivered.rounds[0].message).toContain('A note drafted in the commit lens.');
  });

  test('journey 6 — a concurrent writer surfaces the 409 with zero typed words lost', async ({
    page,
    weaver,
  }) => {
    const session = await weaver.seedSession({
      goal: 'peer concurrency',
      name: 'cr-conflict',
    });
    writeFile(session.work_dir, 'review.txt', 'first\nsecond\nthird\n');

    await page.goto(`${weaver.baseUrl}/s/${session.id}/review`);
    // A first saved word opens the envelope; the page holds its revision.
    const firstComposer = await openComposer(page, 1, 'First words already saved.');
    await firstComposer.getByTestId('review-composer-save').click();
    await expect(firstComposer).toHaveCount(0);
    // Typed-but-unsaved words in a second, open composer.
    const composer = await openComposer(page, 2, 'My local words that must survive a conflict.');
    const textarea = composer.locator('textarea');

    // A peer (or another tab) adds a pending word first, advancing the
    // revision without any SSE hint — pending drafts are private.
    const review = (await readChangesReview(page, weaver.baseUrl, session.id))!;
    await apiAddComment(page, weaver.baseUrl, review.id, review.revision, {
      path: 'review.txt',
      side: 'new',
      start: 3,
      end: 3,
      lines: ['third'],
      body: 'Peer got here first.',
    });

    // Saving against the stale revision refuses with the latest state —
    // and every typed word stays exactly where it was.
    await composer.getByTestId('review-composer-save').click();
    await expect(composer.getByTestId('review-composer-error')).toContainText(
      'Someone else changed this review first',
    );
    await expect(textarea).toHaveValue('My local words that must survive a conflict.');
    // The latest state is loaded: the peer's word is right there in the tray.
    const tray = page.getByTestId('review-submission-tray');
    await expect(tray).toContainText('Peer got here first.');

    // A retry against the fresh state lands every word on one draft.
    await composer.getByTestId('review-composer-save').click();
    await expect(composer).toHaveCount(0);
    await expect(tray.getByTestId('review-tray-pending')).toContainText('3 pending');
  });

  test('journey 7 — live freshness: commits and replies land without a reload, re-snapshots are invisible', async ({
    page,
    weaver,
  }) => {
    const session = await weaver.seedSession({
      goal: 'freshness',
      name: 'cr-freshness',
    });
    const workDir = session.work_dir;
    writeFile(workDir, 'review.txt', 'first\nsecond\nthird\n');

    const created = await page.request.post(`${weaver.baseUrl}/api/reviews/create`, {
      data: { session: session.id, subject_kind: 'changes', subject_key: 'changes' },
    });
    let review = (await created.json()) as ReviewDto;
    review = await apiAddComment(page, weaver.baseUrl, review.id, review.revision, {
      path: 'review.txt',
      side: 'new',
      start: 1,
      end: 1,
      lines: ['first'],
      body: 'Watch the first line.',
    });
    review = await apiSubmit(page, weaver.baseUrl, review.id, review.revision);
    const threadId = review.threads.find((thread) => thread.kind === 'change')!.id;

    await page.goto(`${weaver.baseUrl}/s/${session.id}/review`);
    const card = page.getByTestId(`review-thread-${threadId}`);
    await expect(card).toBeVisible();
    const composer = await openComposer(page, 2, 'Typed words that must survive re-snapshots.');

    // The Commits pane opens cold with nothing over the merge-base…
    await page.getByRole('tab', { name: 'Commits' }).click();
    await expect(page.getByTestId('commits-panel')).toContainText(
      'No commits over the merge-base yet.',
    );
    // …and flipping back is an invisible no-op re-snapshot: the open
    // composer keeps its typed words untouched.
    await page.getByRole('tab', { name: 'Code Review' }).click();
    await expect(composer.locator('textarea')).toHaveValue(
      'Typed words that must survive re-snapshots.',
    );

    // The agent lands a commit while the pane is open…
    writeFile(workDir, 'review.txt', 'first\nsecond\nthird\nlanded 4\n');
    git(workDir, 'add', '.');
    git(workDir, 'commit', '-m', 'agent lands more work');

    // …and answers the delivered thread. Both appear with no manual reload:
    // the reply in its thread, the fresh commit's lines in the same snapshot.
    await weaver.agentReply(
      session,
      review.id,
      threadId,
      'Agent: the new commit is up; reply follows.',
    );
    await expect(card).toContainText('Agent: the new commit is up; reply follows.');
    await expect(page.getByTestId('diff-gutter-new-4')).toBeVisible();

    // Returning to the Commits pane re-snapshots: the agent's commit is
    // listed without a manual refresh.
    await page.getByRole('tab', { name: 'Commits' }).click();
    await expect(page.getByTestId('commits-panel')).toContainText('1 commit');
    // And back on the review pane, the re-snapshot changed nothing the
    // reviewer typed or opened.
    await page.getByRole('tab', { name: 'Code Review' }).click();
    await expect(composer.locator('textarea')).toHaveValue(
      'Typed words that must survive re-snapshots.',
    );
    await expect(card).toContainText('Agent: the new commit is up; reply follows.');
    await expect(page.getByTestId('diff-gutter-new-4')).toBeVisible();
  });

  test('journey 8 — a multi-thousand-line diff paints highlighted and stays highlighted in place', async ({
    page,
    weaver,
  }) => {
    // The 2,600-line module already exists on the base branch, so the
    // session's all-changes diff is two small unstaged hunks deep inside a
    // very large file — the shape a reviewer actually meets.
    const bigLines = Array.from(
      { length: 2_600 },
      (_, index) => `let v${index + 1} = ${index + 1};`,
    );
    const bigText = `${bigLines.join('\n')}\n`;
    writeFile(weaver.repoPath, 'big.rs', bigText);
    git(weaver.repoPath, 'add', 'big.rs');
    if (git(weaver.repoPath, 'status', '--porcelain', 'big.rs').trim().length > 0) {
      git(weaver.repoPath, 'commit', '-m', 'add big module on main');
    }

    const session = await weaver.seedSession({
      goal: 'scale',
      name: 'cr-scale',
    });
    const workDir = session.work_dir;
    const edited = [...bigLines];
    edited[1_249] = 'let v1250 = 1250; // touched mid-file';
    edited[2_449] = 'let v2450 = 2450; // touched near the end';
    writeFile(workDir, 'big.rs', `${edited.join('\n')}\n`);

    await page.goto(`${weaver.baseUrl}/s/${session.id}/review`);
    await expect(page.getByTestId('diff-hunk-table')).toBeVisible();

    /** Every rendered code line carries a semantic hl-* span — highlighting
     *  is unconditional by size, with no plain-fallback ceiling. */
    const highlightStats = () =>
      page.evaluate(() => {
        const codes = Array.from(
          document.querySelectorAll('[data-testid="diff-hunk-table"] .diff-code'),
        );
        let highlighted = 0;
        for (const code of codes) if (code.querySelector('[class*="hl-"]')) highlighted += 1;
        return { total: codes.length, highlighted };
      });

    const first = await highlightStats();
    expect(first.total).toBeGreaterThan(10);
    expect(first.highlighted).toBe(first.total);

    // On-demand context expansion reveals real file text above the hunk —
    // walking down from the top of the file, not a fabricated blank.
    await expect(page.getByTestId('diff-expand-gap').first()).toBeVisible();
    await page.getByTestId('diff-expand-down').first().click();
    await expect(page.getByTestId('diff-gutter-new-1')).toBeVisible();
    await expect(page.getByText('let v1 = 1;', { exact: true }).first()).toBeVisible();

    // An in-place worktree commit changes the snapshot; the pane refreshes
    // without a page reload and highlighting still holds, with the loaded
    // expansion intact.
    git(workDir, 'add', '.');
    git(workDir, 'commit', '-m', 'touch the big module');
    await page.getByTestId('code-review-refresh').click();
    await expect(page.getByTestId('diff-gutter-new-1')).toBeVisible();
    const refreshed = await highlightStats();
    expect(refreshed.highlighted).toBe(refreshed.total);
    expect(refreshed.total).toBeGreaterThan(10);
  });

  test('the scope picker keeps a commit outside the listed first page selected', async ({
    page,
    weaver,
  }) => {
    const session = await weaver.seedSession({
      goal: 'deep link an older commit',
      name: 'cr-old-commit',
    });
    const workDir = session.work_dir;
    // 105 commits: the listing shows only the newest 100, so the oldest
    // tick's scope is real but unlisted.
    let oldestTick = '';
    for (let tick = 1; tick <= 105; tick += 1) {
      writeFile(workDir, 'log.txt', `tick ${tick}\n`);
      git(workDir, 'add', '.');
      git(workDir, 'commit', '-m', `tick ${tick}`);
      if (tick === 1) oldestTick = git(workDir, 'rev-parse', 'HEAD');
    }

    // The Commits tab reports the bounded listing honestly.
    await page.goto(`${weaver.baseUrl}/s/${session.id}/commits`);
    await expect(page.getByTestId('commits-truncated-notice')).toContainText(
      'Showing the newest 100 of 105 commits.',
    );

    // A deep link into the unlisted commit keeps a visible, selected row in
    // the scope picker instead of a blank select.
    await page.goto(`${weaver.baseUrl}/s/${session.id}/review?scope=commit%3A${oldestTick}`);
    const picker = page.getByTestId('review-scope-picker');
    await expect(picker).toHaveValue(`commit:${oldestTick}`);
    await expect(picker.locator('option', { hasText: 'this commit' })).toHaveCount(1);
    await expect(page.getByTestId('review-scope-banner')).toContainText(
      `Reviewing commit ${oldestTick.slice(0, 8)}`,
    );
  });
});
