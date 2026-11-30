import { nextTick, onBeforeUnmount, toValue, watch, type MaybeRefOrGetter } from 'vue';

// Light-dismiss plumbing for the dashboard's nonmodal popovers: while `open`
// holds true, a pointer press anywhere outside `root` calls `close` — observed
// on the capture phase so the press still reaches the outside control. The
// trigger button sits inside `root` (or is named by `keepOn`) and so stays
// exempt, since its own click toggles the state.
export function useDismissablePopover(opts: {
  open: MaybeRefOrGetter<boolean>;
  root: () => HTMLElement | null;
  close: () => void;
  /** Return true for a press target that belongs to the popover after all. */
  keepOn?: (target: Element) => boolean;
}) {
  function onOutsidePointerDown(event: PointerEvent) {
    const target = event.target;
    if (!(target instanceof Element)) return;
    if (opts.keepOn?.(target)) return;
    if (opts.root()?.contains(target)) return;
    opts.close();
  }

  watch(
    () => toValue(opts.open),
    async (isOpen) => {
      document.removeEventListener('pointerdown', onOutsidePointerDown, true);
      if (!isOpen) return;
      await nextTick();
      if (toValue(opts.open)) {
        document.addEventListener('pointerdown', onOutsidePointerDown, true);
      }
    },
  );
  onBeforeUnmount(() => document.removeEventListener('pointerdown', onOutsidePointerDown, true));
}
