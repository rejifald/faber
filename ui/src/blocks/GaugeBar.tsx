import type { ReactNode } from 'react';
import type { GaugeModel } from '../popover/gauges';

// The bar's corner radius and the fit mark's stroke, in px: geometry inside the drawn mark
// (guidelines § Scales). The bar's height is the theme's `h-gauge`.
const RADIUS = 1.5;
const MARK = 2;

const fillTone = (g: GaugeModel) =>
  g.bind === 'ok' ? 'fill-fg' : g.bind === 'warn' ? 'fill-amber' : g.off ? 'fill-faint' : 'fill-muted';
const captionTone = (g: GaugeModel) =>
  g.bind === 'ok' ? 'font-semibold text-fg-strong' : g.bind === 'warn' ? 'font-semibold text-amber' : g.off ? 'font-medium text-muted' : 'font-medium text-fg-strong';

/** A fraction as an SVG length: a share of the bar's width, whatever the column is. */
const pct = (f: number) => `${f * 100}%`;

/** A full-width rounded track, or one slot's segment of it. */
function Track({ className }: { className: string }) {
  return (
    <svg width="100%" aria-hidden className="block h-gauge min-w-0 flex-1">
      <rect width="100%" height="100%" rx={RADIUS} className={className} />
    </svg>
  );
}

/** The bar: one segment per slot, or a track with its fill and the fit mark. */
function Bar({ gauge }: { gauge: GaugeModel }) {
  if (gauge.segs) {
    return (
      <span aria-hidden className="flex gap-3xs">
        {Array.from({ length: gauge.segs }, (_, i) => (
          <Track key={i} className={i < (gauge.filled ?? 0) ? fillTone(gauge) : 'fill-border'} />
        ))}
      </span>
    );
  }
  return (
    <svg width="100%" aria-hidden className="block h-gauge overflow-visible">
      <rect width="100%" height="100%" rx={RADIUS} className="fill-border" />
      <rect width={pct(gauge.fill ?? 0)} height="100%" rx={RADIUS} className={fillTone(gauge)} />
      {gauge.mark != null && (
        // Under the fill the tick is cut out of it in the card's colour, so it shows on any fill.
        <line
          x1={pct(gauge.mark)}
          x2={pct(gauge.mark)}
          y1={0}
          y2="100%"
          strokeWidth={MARK}
          className={gauge.mark < (gauge.fill ?? 0) ? 'stroke-ground' : 'stroke-fg-strong'}
        />
      )}
    </svg>
  );
}

export interface GaugeBarProps {
  /** The gate: its caption, figures, fill, fit mark and whether it binds. Omit for the loading frame's empty track. */
  gauge?: GaugeModel;
  /** The loading frame's caption, shown over an empty track before the first snapshot. */
  placeholder?: string;
  /** Drawn after the value on the caption line: the chevron of the row that opens. */
  end?: ReactNode;
}

/**
 * One gate in force as a row: its name, marked "binds" on the gate that limits the next job, its
 * real figures ("5.5 / 8.0 GiB"), and a 6 px bar under them. The binding gate's name is semibold
 * and its bar ink, both amber only while something waits there, so colour on a gauge always means
 * a job waits; a CPU gate not in `auto` is muted, its bar faint. Slots draw one segment per slot. A tick marks
 * where the next typical job would no longer fit, cut out of the fill once the fill passes it. It
 * has no padding of its own: the gate row that holds it sets that.
 *
 * @useWhen the summary of a GateRow, one per gate in force (popover.md § Hero); alone, the loading frame.
 * @states default, binding, binding while something waits, not gated, slots, slots binding, no fit mark, with an end mark, loading
 */
export function GaugeBar({ gauge, placeholder, end }: GaugeBarProps) {
  if (!gauge) {
    return (
      <div className="flex flex-col gap-xs">
        <span className="flex items-center gap-sm">
          <span className="min-w-0 flex-1 truncate text-body text-muted">{placeholder}</span>
          <span className="h-lg w-1/4 rounded-full bg-surface-2" />
        </span>
        <span aria-hidden className="flex">
          <Track className="fill-border" />
        </span>
      </div>
    );
  }
  return (
    <div role="img" aria-label={gauge.aria} title={gauge.aria} className="flex flex-col gap-xs">
      <span className="flex items-center gap-sm">
        {/* The name gives way before "binds": the marker is what says this gate limits the next job. */}
        <span className={`flex min-w-0 flex-1 text-left text-body ${captionTone(gauge)}`}>
          <span className="min-w-0 truncate">{gauge.caption}</span>
          {gauge.bind && <span className="shrink-0 whitespace-pre"> binds</span>}
        </span>
        <span className={`shrink-0 font-mono text-small whitespace-nowrap ${gauge.off ? 'text-muted' : 'text-fg-strong'}`}>{gauge.value}</span>
        {end}
      </span>
      <Bar gauge={gauge} />
    </div>
  );
}
