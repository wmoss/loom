// The collapsible file tree for the diff rail: changed files grouped by
// directory with single-child directory compaction (`crates/loom-ctx/src`
// is one node, not three), rolled-up +N/−M counts, the generated-file flag
// so large lockfiles start collapsed, and per-file pending-comment counts.
// Pure data in, pure tree out.

import type { ChangeFile, ChangeFileStatus } from '../types';

export interface DiffTreeDirectory {
  type: 'dir';
  /** Compacted display name — single-child chains merged with '/'. */
  name: string;
  /** The full path prefix this node covers. */
  path: string;
  /** Rolled-up counts across everything beneath (null counts read as 0). */
  additions: number;
  deletions: number;
  children: DiffTreeNode[];
}

export interface DiffTreeFile {
  type: 'file';
  name: string;
  /** Display path (repo-relative). */
  path: string;
  /** URL-safe base64 path bytes — the file's identity for selection and
   *  pending-count lookups. */
  pathBytes: string;
  status: ChangeFileStatus;
  additions: number | null;
  deletions: number | null;
  generated: boolean;
  pendingCount: number;
}

export type DiffTreeNode = DiffTreeDirectory | DiffTreeFile;

interface MutableDirectory {
  name: string;
  path: string;
  dirs: Map<string, MutableDirectory>;
  files: DiffTreeFile[];
  additions: number;
  deletions: number;
}

function newDirectory(name: string, path: string): MutableDirectory {
  return { name, path, dirs: new Map(), files: [], additions: 0, deletions: 0 };
}

function sortEntries(a: DiffTreeNode, b: DiffTreeNode): number {
  if (a.type !== b.type) return a.type === 'dir' ? -1 : 1;
  return a.name.localeCompare(b.name);
}

/** Compact single-child directory chains: a directory whose only child is
 * another directory merges into one node (`src` + only `lib` → `src/lib`),
 * so deep lone chains read as one hop. */
function compact(directory: DiffTreeDirectory): DiffTreeDirectory {
  let children = directory.children.map((child) => (child.type === 'dir' ? compact(child) : child));
  children.sort(sortEntries);
  let name = directory.name;
  let path = directory.path;
  while (children.length === 1 && children[0].type === 'dir') {
    const only = children[0] as DiffTreeDirectory;
    name = `${name}/${only.name}`;
    path = only.path;
    children = only.children;
  }
  return {
    type: 'dir',
    name,
    path,
    additions: directory.additions,
    deletions: directory.deletions,
    children,
  };
}

/**
 * Build the rail tree for a change set's files. `pendingCounts` maps path
 * bytes → the file's pending-comment count (the review's own drafts, shown
 * beside the file wherever its content renders).
 */
export function buildDiffTree(
  files: readonly ChangeFile[],
  pendingCounts: Readonly<Record<string, number>> = {},
): DiffTreeNode[] {
  const root = newDirectory('', '');
  for (const file of files) {
    const segments = file.path.display.split('/');
    let dir = root;
    dir.additions += file.additions ?? 0;
    dir.deletions += file.deletions ?? 0;
    for (let i = 0; i < segments.length - 1; i++) {
      const name = segments[i];
      let child = dir.dirs.get(name);
      if (!child) {
        child = newDirectory(name, segments.slice(0, i + 1).join('/'));
        dir.dirs.set(name, child);
      }
      child.additions += file.additions ?? 0;
      child.deletions += file.deletions ?? 0;
      dir = child;
    }
    const name = segments[segments.length - 1];
    dir.files.push({
      type: 'file',
      name,
      path: file.path.display,
      pathBytes: file.path.bytes,
      status: file.status,
      additions: file.additions,
      deletions: file.deletions,
      generated: file.generated,
      pendingCount: pendingCounts[file.path.bytes] ?? 0,
    });
  }

  const toNode = (dir: MutableDirectory, name: string, path: string): DiffTreeDirectory => {
    const children: DiffTreeNode[] = [
      ...[...dir.dirs.values()].map((child) => toNode(child, child.name, child.path)),
      ...dir.files,
    ];
    children.sort(sortEntries);
    return {
      type: 'dir',
      name,
      path,
      additions: dir.additions,
      deletions: dir.deletions,
      children,
    };
  };

  const entries: DiffTreeNode[] = [
    ...[...root.dirs.values()].map((child) => compact(toNode(child, child.name, child.path))),
    ...root.files,
  ];
  entries.sort(sortEntries);
  return entries;
}
