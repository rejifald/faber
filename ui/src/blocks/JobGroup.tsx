import { ChevronGap, Disclosure, DisclosureChevron } from '../kit';
import type { Group, JobLine, JobStatus, PipKind } from '../popover/groups';
import { PipStrip } from './PipStrip';

const STATUS: Record<JobStatus['kind'], string> = {
  step: 'font-mono text-small text-muted',
  waiting: 'text-small font-medium text-amber',
  frozen: 'text-small font-medium text-amber',
  fault: 'text-small font-medium text-red',
  done: 'text-small text-muted',
};

const NOTE = { amber: 'text-amber', red: 'text-red' };

/** A job's node on the rail is its status as a pip: a job on a step is a running one. */
const pipKind = (status: JobStatus['kind']): PipKind => (status === 'step' ? 'running' : status);

/** `ageMs` is the group pip's of the same job, so a done node fades with the pip on the row. */
function Line({ job, ageMs }: { job: JobLine; ageMs?: number }) {
  return (
    <div title={job.title} className="relative flex items-center gap-sm py-2xs">
      {/* The ground behind the pip masks the rail around it. */}
      <span className="flex bg-ground py-3xs">
        <PipStrip pips={[{ kind: pipKind(job.status.kind), key: job.key, ageMs }]} />
      </span>
      <span className="min-w-0 flex-1 truncate pl-2xs text-small text-fg">{job.name}</span>
      {job.status.text && <span className={`shrink-0 ${STATUS[job.status.kind]}`}>{job.status.text}</span>}
      <span className="w-age shrink-0 text-right font-mono text-small whitespace-nowrap text-muted">{job.age}</span>
      <ChevronGap />
    </div>
  );
}

export interface JobGroupProps {
  /** The group: its name, pips, age, note and job lines. */
  group: Group;
  /** Whether its job lines show. One group is open at a time; the screen keeps which. */
  open: boolean;
  /** Called when the row is pressed. */
  onOpenChange: (open: boolean) => void;
}

/**
 * One PR (or one workflow of a repo) in the popover: name, a pip per job and the age, with a
 * line under it when a job is frozen or only runner faults are left. Waiting has no line: the clock
 * pips say it waits, and the open row's job lines say why. Pressing it
 * lists its jobs under it on a rail, each job's pip as its node: name, step `i/n` (or why it
 * waits, or how it finished), and elapsed.
 *
 * @useWhen the popover's job list, one per group, live groups first (popover/anatomy.md § 6).
 * @states running, mixed, all waiting, frozen, done, fault only, overflow bar, hover, open
 */
export function JobGroup({ group, open, onOpenChange }: JobGroupProps) {
  const summary = (
    // Its own column: the note sits closer under the name than a gate's bar under its caption.
    <span className="flex flex-col gap-3xs">
      <span className="flex items-center gap-sm">
        <span className="min-w-0 flex-1 truncate font-semibold text-fg-strong">
          {group.name}
          {group.workflow && <span className="pl-xs font-normal text-muted">{group.workflow}</span>}
        </span>
        <PipStrip pips={group.pips} />
        <span className="w-age shrink-0 text-right font-mono text-small whitespace-nowrap text-muted">{group.age}</span>
        <DisclosureChevron />
      </span>
      {group.note && (
        <span className={`truncate text-small font-medium ${NOTE[group.note.tone]}`}>
          {group.note.text}
        </span>
      )}
    </span>
  );
  return (
    <Disclosure
      density="loose"
      summary={summary}
      label={group.label}
      title={group.title}
      open={open}
      onOpenChange={onOpenChange}
    >
      <div className="relative flex flex-col px-xl pb-sm">
        {/* The rail: down the middle of the 9 px pip column, from the first pip to the last. */}
        <span aria-hidden className="absolute top-lg bottom-2xl left-2xl w-px bg-border" />
        {group.jobs.map((j) => (
          <Line key={j.key} job={j} ageMs={group.pips.find((p) => p.key === j.key)?.ageMs} />
        ))}
      </div>
    </Disclosure>
  );
}
