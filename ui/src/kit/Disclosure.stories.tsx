import type { Meta, StoryObj } from '@storybook/react-vite';
import { useState } from 'react';
import { ChevronGap, Disclosure, DisclosureChevron, type DisclosureProps } from './Disclosure';

// Disclosure's @states (closed, hover, pressed, open, focus-visible), its three densities and its
// chevron, drawn as the popover uses it.

interface ExampleProps {
  open?: boolean;
  density?: DisclosureProps['density'];
  chevron?: boolean;
}

function Example({ open: initial = false, density, chevron = false }: ExampleProps) {
  const [open, setOpen] = useState(initial);
  return (
    <div className="w-popover rounded-lg border border-border bg-ground py-xs">
      <Disclosure
        label="demo/PR-2741, 3 running, 6 minutes"
        title="feature/cache"
        open={open}
        onOpenChange={setOpen}
        density={density}
        summary={
          <span className="flex items-center gap-sm">
            <span className="flex-1 font-semibold text-fg-strong">demo/PR-2741</span>
            <span className="w-age shrink-0 text-right font-mono text-small text-muted">6m</span>
            {chevron && <DisclosureChevron />}
          </span>
        }
      >
        <p className="py-3xs pr-xl pl-4xl text-body text-muted">api e2e</p>
        <p className="py-3xs pr-xl pl-4xl text-body text-muted">web unit</p>
      </Disclosure>
      {chevron && (
        <div className="flex items-center gap-sm px-xl py-xs">
          <span className="flex-1 text-fg-strong">demo/PR-2750</span>
          <span className="w-age shrink-0 text-right font-mono text-small text-muted">2m</span>
          <ChevronGap />
        </div>
      )}
    </div>
  );
}

const meta = {
  title: 'Kit/Disclosure',
  component: Disclosure,
  args: { summary: null, label: '', open: false, onOpenChange: () => {}, children: null },
  render: () => <Example />,
} satisfies Meta<typeof Disclosure>;
export default meta;
type Story = StoryObj<typeof meta>;

export const Closed: Story = {};
export const Hover: Story = { parameters: { force: { hover: 'button' } } };
export const Pressed: Story = { parameters: { force: { pressed: 'button' } } };
export const Open: Story = { render: () => <Example open /> };
export const Tight: Story = { render: () => <Example density="tight" /> };
export const Normal: Story = { render: () => <Example density="normal" /> };
export const Loose: Story = { render: () => <Example density="loose" /> };
/** The chevron ends the summary's line; the row under it does not open and ends in `ChevronGap`. */
export const Chevron: Story = { render: () => <Example chevron /> };
export const ChevronOpen: Story = { render: () => <Example chevron open /> };
export const FocusVisible: Story = { parameters: { force: { 'focus-visible': 'button' } } };
