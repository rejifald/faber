import { useEffect, useId, useRef, useState, type KeyboardEvent } from 'react';
import { Download, Info, OctagonAlert, Pause, Snowflake, TriangleAlert, X, type LucideIcon } from 'lucide-react';
import { Button, Icon, IconButton } from '../kit';
import { DISMISS, MARK, plainText, titleAndLine, type AttentionIcon, type AttentionRow as Row, type Part, type RowAction, type Severity } from '../popover/attention';
import { Pipe } from './Pipe';

/** Each row glyph's lucide icon; the dismissed list draws the same marks. */
export const rowIcons: Record<AttentionIcon, LucideIcon> = {
  alert: TriangleAlert,
  pause: Pause,
  frozen: Snowflake,
  info: Info,
  update: Download,
};

/**
 * The glyph a popover row draws: a bad `alert` is an octagon, so it differs from a warning by
 * shape as well as colour. The dismissed list draws the same.
 */
export const rowGlyph = (sev: Severity, icon: AttentionIcon): LucideIcon => (icon === 'alert' && sev === 'bad' ? OctagonAlert : rowIcons[icon]);

/** The round mark's fill, by severity; its glyph takes `MARK`'s colour (guidelines.md, Colour). */
const FILL: Record<Severity, string> = { bad: 'bg-red-soft', warn: 'bg-amber-soft', info: 'bg-surface-2' };

/** One run of a row's words, set as text: the head bold, a value mono, a pipe between independent values. */
export function text(p: Part, i: number) {
  if (typeof p === 'string') return p;
  if ('strong' in p) return <strong key={i} className="font-bold text-fg-strong">{p.strong}</strong>;
  if ('mono' in p) return <span key={i} className="font-mono text-caption">{p.mono}</span>;
  return <Pipe key={i} />;
}

/** One run of the line under a row's title: a value in mono, and a space between independent values. */
function inLine(p: Part, i: number) {
  if (typeof p === 'string') return p;
  if ('strong' in p) return <strong key={i} className="font-semibold text-fg-strong">{p.strong}</strong>;
  if ('mono' in p) return <span key={i} className="font-mono text-fg">{p.mono}</span>;
  return ' ';
}

export interface AttentionRowProps {
  /** The issue: severity, glyph, words and its actions. Daemon text arrives as string parts and is set as text. */
  row: Row;
  /** The label of this row's action that is in flight: it shows loading and the row's other actions wait. */
  pending?: string;
  /** What the last press of an action reported, until the row goes away or the action is pressed again. */
  error?: string;
  /** Runs an action; the screen tracks it as pending until it settles. */
  onAction?: (action: RowAction) => void;
  /** Hides the row (ADR-0064); only a row that does not stop jobs gets it. Pending as `Dismiss`. */
  onDismiss?: () => void;
  /** Whether a row with `details` starts open (a story's open state). */
  defaultDetailsOpen?: boolean;
  /** Puts the actions under the line, for the 308 px card; otherwise they sit at the row's end. */
  stacked?: boolean;
}

/**
 * One active issue in the popover's attention list: a row on the card's ground with a round mark
 * for its severity (red, amber, neutral), its title, a line clamped at three lines with the whole
 * text on hover, and its inline actions on the `md` step, the first a quiet filled button and the
 * rest text buttons. They sit at the row's end, or under the line when `stacked`.
 *
 * @useWhen the popover's attention list, one per active issue, worst first (popover.md). Not for
 * the healthy state: a healthy popover shows no row.
 * An action with `confirm` asks in place first: its question and consequence, Cancel and the
 * confirmed action, where the actions were. Focus moves to Cancel, Escape cancels, and either
 * answer hands focus back to the action that asked.
 *
 * A row that does not stop jobs carries a quiet Dismiss (×) at its end (ADR-0064). A row with
 * `details` (acknowledged trust changes) opens in place to list them.
 *
 * @states bad, warn, info, title only, with actions, stacked with actions, action pending, action failed, confirming, dismissable, dismiss pending, dismiss failed, with details, details open
 */
export function AttentionRow({ row, pending, error, onAction, onDismiss, defaultDetailsOpen = false, stacked = false }: AttentionRowProps) {
  const [asking, setAsking] = useState<RowAction | null>(null);
  const [detailsOpen, setDetailsOpen] = useState(defaultDetailsOpen);
  const detailsId = useId();
  const consequenceId = useId();
  const cancel = useRef<HTMLButtonElement>(null);
  const buttons = useRef(new Map<string, HTMLButtonElement>());
  // The action whose confirmation just closed: it takes focus back once it is drawn again.
  const returnTo = useRef<string | null>(null);
  useEffect(() => {
    if (asking) cancel.current?.focus();
    else if (returnTo.current) {
      buttons.current.get(returnTo.current)?.focus();
      returnTo.current = null;
    }
  }, [asking]);
  const press = (a: RowAction) => (a.confirm ? setAsking(a) : onAction?.(a));
  const close = (run: boolean) => {
    if (!asking) return;
    returnTo.current = asking.label;
    setAsking(null);
    if (run) onAction?.(asking);
  };
  const onKeyDown = (e: KeyboardEvent) => {
    if (e.key === 'Escape') {
      e.stopPropagation();
      close(false);
    }
  };
  const { title, line } = titleAndLine(row.parts);
  const actions = !asking && row.actions && row.actions.length > 0 && (
    <div className={stacked ? 'flex flex-wrap items-center gap-3xs pt-xs' : 'flex shrink-0 items-center gap-3xs self-center'}>
      {row.actions.map((a, i) => (
        <Button
          key={a.label}
          ref={(el: HTMLButtonElement | null) => {
            if (el) buttons.current.set(a.label, el);
            else buttons.current.delete(a.label);
          }}
          size="md"
          variant={i === 0 ? 'tonal' : 'link'}
          loading={pending === a.label}
          disabled={pending !== undefined && pending !== a.label}
          onClick={() => press(a)}
        >
          {a.label}
        </Button>
      ))}
    </div>
  );
  return (
    <div className="flex items-start gap-md py-md pr-lg pl-xl text-small text-fg" title={plainText(row.parts)}>
      <span aria-hidden className={`flex size-3xl shrink-0 items-center justify-center rounded-full ${FILL[row.sev]} ${MARK[row.sev]}`}>
        <Icon icon={rowGlyph(row.sev, row.icon)} size="md" />
      </span>
      <div className="flex min-w-0 flex-1 flex-col gap-px">
        <p className="text-body font-semibold text-fg-strong wrap-anywhere">{title.map((p) => (p as { strong: string }).strong)}</p>
        {/* One box, so an empty status adds no gap and is there before an error arrives. */}
        <div>
          {line.length > 0 && <p className="line-clamp-3 wrap-anywhere text-muted">{line.map(inLine)}</p>}
          {!asking && (actions || onDismiss) && (
            <span role="status" className="block text-caption text-red">
              {error}
            </span>
          )}
        </div>
        {asking?.confirm && (
          <section
            role="alertdialog"
            aria-label={asking.confirm.question}
            aria-describedby={consequenceId}
            onKeyDown={onKeyDown}
            className="flex flex-col gap-xs pt-xs"
          >
            <p className="font-semibold text-fg-strong">{asking.confirm.question}</p>
            <p id={consequenceId} className="text-muted">
              {asking.confirm.consequence}
            </p>
            {/* Pulled out by the link button's own padding, so Cancel starts on the text column. */}
            <div className="-ml-md flex flex-wrap items-center gap-sm">
              <Button ref={cancel} size="md" variant="link" onClick={() => close(false)}>
                Cancel
              </Button>
              <Button size="md" variant="primary" onClick={() => close(true)}>
                {asking.confirm.label}
              </Button>
            </div>
          </section>
        )}
        {row.details && detailsOpen && (
          <ul id={detailsId} className="flex flex-col gap-2xs text-muted">
            {row.details.lines.map((detail, i) => (
              <li key={i} className="wrap-anywhere">
                {detail.map(inLine)}
              </li>
            ))}
          </ul>
        )}
        {row.details && (
          <div className="-ml-md flex items-center">
            <Button size="md" variant="link" aria-expanded={detailsOpen} aria-controls={detailsId} onClick={() => setDetailsOpen(!detailsOpen)}>
              {detailsOpen ? `Hide ${row.details.label}` : `Show ${row.details.label}`}
            </Button>
          </div>
        )}
        {stacked && actions}
      </div>
      {!stacked && actions}
      {onDismiss && !asking && (
        <span className={`flex shrink-0 ${stacked ? 'items-start' : 'self-center'}`}>
          <IconButton
            icon={X}
            size="md"
            label={DISMISS}
            loading={pending === DISMISS}
            disabled={pending !== undefined && pending !== DISMISS}
            onClick={onDismiss}
          />
        </span>
      )}
    </div>
  );
}
