export interface Fact {
  /** The term, in words. Set as text; truncates when long. */
  label: string;
  /** The value. Set as text. */
  value: string;
  /** A word, not a figure: set in the body face rather than mono. */
  word?: boolean;
}

export interface FactListProps {
  /** The facts, in order. */
  facts: Fact[];
  /** No side or top padding, for a list whose parent already sets it: the offline block. */
  flush?: boolean;
}

/**
 * The term and value lines under an open popover row: the term muted on the left, the value
 * right-aligned, figures in mono and words in the body face. Popover density: tighter than the
 * dashboard's KeyValueList.
 *
 * @useWhen inside an open GateRow or VmRow, listing what the row is made of. For the dashboard's
 * facts use KeyValueList.
 * @states default, with a word value, long label, flush, flush with a long word value
 */
export function FactList({ facts, flush }: FactListProps) {
  return (
    <dl className={`flex flex-col gap-2xs text-small ${flush ? '' : 'px-xl pt-xs'}`}>
      {facts.map((f) => {
        // In a flush list a word wraps, so a long error from the daemon stays in the card; its
        // term keeps its width. A figure never wraps.
        const wraps = flush && f.word;
        return (
          <div key={f.label} className="flex items-baseline gap-sm">
            <dt className={wraps ? 'shrink-0 text-muted' : 'min-w-0 flex-1 truncate text-muted'}>{f.label}</dt>
            <dd
              className={`${wraps ? 'min-w-0 flex-1 text-right wrap-anywhere' : 'shrink-0 whitespace-nowrap'} ${f.word ? 'text-fg' : 'font-mono text-small tabular-nums text-fg-strong'}`}
            >
              {f.value}
            </dd>
          </div>
        );
      })}
    </dl>
  );
}
