import type { Meta, StoryObj } from '@storybook/react-vite';
import { useState } from 'react';
import { full, jobsWeek, NOW, quiet, runFootprint } from '../dashboard/fixtures';
import { Dashboard, type DashboardProps, type ViewId } from './Dashboard';

// One story per state in Dashboard's @states. The sidebar routes between views in place.

// A release staged for the idle window, as Maintenance's UpdateReady story has it.
const updateReady = {
  ...quiet,
  update: { ...quiet.update, available: '0.4.2', candidate_reason: 'newest release', phase: { phase: 'waiting_idle' as const, version: '0.4.2' } },
};

function Live(props: Partial<DashboardProps> & { start?: ViewId }) {
  const [view, setView] = useState<ViewId>(props.start ?? 'overview');
  return (
    <Dashboard
      state={full}
      now={NOW}
      stale={false}
      sessionEnded={null}
      run={() => Promise.resolve()}
      loadJobs={async () => jobsWeek}
      loadRun={async () => runFootprint}
      {...props}
      view={view}
      onNavigate={setView}
    />
  );
}

const meta = {
  title: 'Screens/Dashboard',
  component: Dashboard,
  parameters: { layout: 'fullscreen' },
  args: { state: full, now: NOW, stale: false, sessionEnded: null, run: () => Promise.resolve(), view: 'overview', onNavigate: () => {} },
} satisfies Meta<typeof Dashboard>;
export default meta;
type Story = StoryObj<typeof meta>;

export const Connecting: Story = { render: () => <Live state={null} /> };
export const Overview: Story = { render: () => <Live /> };
export const Activity: Story = { render: () => <Live start="activity" /> };
export const Jobs: Story = { render: () => <Live start="jobs" /> };
export const Memory: Story = { render: () => <Live start="memory" /> };
export const Maintenance: Story = { render: () => <Live start="maintenance" /> };
export const Stale: Story = { render: () => <Live stale /> };
export const SessionEnded: Story = { render: () => <Live sessionEnded="The daemon restarted (an update or a restart)" /> };
/** An update is ready: on a view that does not offer it, the sidebar's foot card does. */
export const UpdatePending: Story = { render: () => <Live state={updateReady} start="activity" /> };
/** The same update on Maintenance, whose Updates tile offers it: no foot card, so one Install now. */
export const UpdateOfferedByTheView: Story = { render: () => <Live state={updateReady} start="maintenance" /> };
/** And on Overview, whose "Update staged" alarm offers it: again no foot card. */
export const UpdateOfferedByAnAlarm: Story = { render: () => <Live state={updateReady} start="overview" /> };
export const Quiet: Story = { render: () => <Live state={quiet} /> };
