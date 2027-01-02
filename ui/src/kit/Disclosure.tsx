import { Collapsible } from '@base-ui/react/collapsible';
import { ChevronDown } from 'lucide-react';
import type { ReactNode } from 'react';
import { Icon } from './Icon';
import { cx, focusRingInset, iconSize } from './ladder';

/** The trigger's vertical padding per density: 6, 8 and 10 px. */
const densities = { tight: 'py-xs', normal: 'py-sm', loose: 'py-md' } as const;

export interface DisclosureProps {
  /** The row itself: what shows while it is shut. Its parts keep their own colours on hover: the tint is neutral. */
  summary: ReactNode;
  /** The row's accessible name, in words: what the summary's marks say (`demo/PR-2741, 3 running, 6 minutes`). */
  label: string;
  /** Free text shown on hover: identity strings too long for the row. */
  title?: string;
  /** Whether the content shows. Controlled: the screen keeps one open at a time. */
  open: boolean;
  /** Called with the new state when the row is pressed. */
  onOpenChange: (open: boolean) => void;
  /** The row's height: `tight` for a one-line fact, `normal` (the default) or `loose` for a row that leads a list. */
  density?: keyof typeof densities;
  /** What opens under the row. It brings its own padding. */
  children: ReactNode;
}

/**
 * A row that opens in place to show what is under it, wrapping Base UI's Collapsible. Drawn as a
 * ledger row: full bleed, no fill at rest or while open, a neutral fill on hover (`surface-2`)
 * and a stronger one while pressed (`border-soft`). Its parent sets no side padding; the row's
 * own 16 px lines its text up with the card's. The focus ring is drawn inside the row, since a
 * full-bleed row has no room outside it. The block puts `DisclosureChevron` at the end of the
 * summary's first line, and `ChevronGap` at the end of a row beside it that does not open.
 *
 * @useWhen a list row whose detail is a few lines more of the same thing: a job group and its
 * jobs. For actions use Menu; for a page section use the surface's own heading.
 * @states closed, hover, pressed, open, focus-visible
 */
export function Disclosure({ summary, label, title, open, onOpenChange, density = 'normal', children }: DisclosureProps) {
  return (
    <Collapsible.Root open={open} onOpenChange={onOpenChange}>
      <Collapsible.Trigger
        aria-label={label}
        title={title}
        className={cx(
          'group/disclosure flex w-full flex-col items-stretch gap-xs px-xl text-left text-body',
          densities[density],
          'cursor-default select-none text-fg',
          'hover:bg-surface-2 active:bg-border-soft',
          focusRingInset,
        )}
      >
        {summary}
      </Collapsible.Trigger>
      <Collapsible.Panel className="flex flex-col">{children}</Collapsible.Panel>
    </Collapsible.Root>
  );
}

/**
 * The mark of a row that opens: down while it is shut, turned up while it is open. It reads the
 * state of the `Disclosure` trigger around it. Decorative: the trigger's `aria-expanded` says it.
 *
 * @useWhen at the end of a `Disclosure` summary's first line. A row that does not open takes `ChevronGap`.
 * @states closed, open
 */
export function DisclosureChevron() {
  return (
    <span className="flex shrink-0 text-caption text-muted transition-transform group-data-panel-open/disclosure:rotate-180 motion-reduce:transition-none">
      <Icon icon={ChevronDown} size="sm" />
    </span>
  );
}

/**
 * An empty box of the chevron's size, hidden from assistive tech.
 *
 * @useWhen at the end of a row that does not open, so ages line up down a column of rows that do.
 * @states default
 */
export function ChevronGap() {
  return (
    <span aria-hidden className="flex shrink-0 text-caption">
      <span className={iconSize.sm} />
    </span>
  );
}
