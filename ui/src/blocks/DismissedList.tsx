import { ChevronRight } from 'lucide-react';
import { useId } from 'react';
import { Button, Icon, RowButton } from '../kit';
import { cx } from '../kit/ladder';
import { MARK, RESTORE_ALL, plainText, type AttentionRow, type Part } from '../popover/attention';
import { Pipe } from './Pipe';
import { rowGlyph, rowIcons } from './AttentionRow';

/** A dismissed row's words, quieter than a live row's: the head semibold in the list's muted ink. */
function quiet(p: Part, i: number, card: boolean) {
  if (typeof p === 'string') return p;
  if ('strong' in p) return <span key={i} className="font-semibold">{p.strong}</span>;
  if ('mono' in p) return <span key={i} className={card ? 'font-mono text-caption' : 'font-mono'}>{p.mono}</span>;
  return card ? <Pipe key={i} /> : ' ';
}

export interface DismissedListProps {
  /** The dismissed rows whose cause is still active, worst first. Daemon text is set as text. */
  rows: AttentionRow[];
  /** Whether the list shows. The screen keeps it. */
  open: boolean;
  /** Called with the new state when the line is pressed. */
  onOpenChange: (open: boolean) => void;
  /** Shows a row again: its key, or none for every row. */
  onRestore: (key?: string) => void;
  /** The key whose Restore is in flight, or `RESTORE_ALL`: it shows loading and the others wait. */
  pending?: string;
  /** What the last Restore reported, until it is pressed again. */
  error?: string;
  /** Set on the dashboard, where it stands alone among cards: it draws in a card of its own. */
  card?: boolean;
}

/**
 * The attention rows the operator dismissed while their cause is still active (ADR-0064 § 2),
 * folded into one quiet line, "N dismissed", so nothing disappears silently. Pressed, it opens
 * in place to list each row's words, muted, with its severity mark and Restore; with more than
 * one, Restore all ends the list. No fill, radius or accent: a line of the list it ends. On the
 * popover it sits on the attention rows' grid: chevron and glyphs in the mark's column, words
 * where the titles start. In a card (the dashboard) it keeps the tighter grid of the card's lines.
 *
 * @useWhen after the attention rows (popover) or the alarm cards (dashboard rail, Memory's
 * warnings), only while a dismissed row is still active. Never counted in a severity tally.
 * @states collapsed, open, restore pending, restore failed, in a card
 */
export function DismissedList({ rows, open, onOpenChange, onRestore, pending, error, card }: DismissedListProps) {
  const listId = useId();
  if (!rows.length) return null;
  const busy = (key: string) => pending !== undefined && pending !== key;
  return (
    <div className={cx('flex flex-col', card && 'rounded-lg border border-border bg-surface py-2xs')}>
      <RowButton density={card ? 'tight' : 'normal'} expanded={open} controls={listId} onClick={() => onOpenChange(!open)}>
        <span className={cx('flex items-center', card ? 'gap-sm font-normal text-muted' : 'gap-md text-muted')}>
          <span
            className={cx(
              'flex transition-transform group-hover/row:text-fg motion-reduce:transition-none',
              card ? 'text-faint' : 'w-3xl shrink-0 justify-center',
              open && 'rotate-90',
            )}
          >
            <Icon icon={ChevronRight} size="sm" />
          </span>
          {`${rows.length} dismissed`}
        </span>
      </RowButton>
      {open && (
        <ul id={listId} className="flex flex-col gap-2xs pb-xs">
          {rows.map((r) => (
            <li key={r.key} className={cx('flex px-xl text-small text-muted', card ? 'items-start gap-sm' : 'items-center gap-md')}>
              <span className={card ? MARK[r.sev] : `flex size-3xl shrink-0 items-center justify-center ${MARK[r.sev]}`}>
                {card ? <Icon icon={rowIcons[r.icon]} size="sm" leading /> : <Icon icon={rowGlyph(r.sev, r.icon)} size="md" />}
              </span>
              <p className="min-w-0 flex-1 line-clamp-2 wrap-anywhere" title={plainText(r.parts)}>
                {r.parts.map((p, i) => quiet(p, i, !!card))}
              </p>
              <Button size={card ? 'sm' : 'md'} variant="link" loading={pending === r.key} disabled={busy(r.key)} onClick={() => onRestore(r.key)}>
                Restore
              </Button>
            </li>
          ))}
          {rows.length > 1 && (
            <li className={cx('flex items-center px-xl', !card && 'gap-md')}>
              {!card && <span aria-hidden className="w-3xl shrink-0" />}
              {/* On the popover, pulled out by the link button's own padding, so its label starts on the text column. */}
              <span className={cx('flex', !card && '-ml-md')}>
                <Button size={card ? 'sm' : 'md'} variant="link" loading={pending === RESTORE_ALL} disabled={busy(RESTORE_ALL)} onClick={() => onRestore()}>
                  Restore all
                </Button>
              </span>
            </li>
          )}
          <li role="status" className="px-xl text-caption text-red empty:hidden">
            {error && !card ? (
              <span className="flex gap-md">
                <span aria-hidden className="w-3xl shrink-0" />
                {error}
              </span>
            ) : (
              error
            )}
          </li>
        </ul>
      )}
    </div>
  );
}
