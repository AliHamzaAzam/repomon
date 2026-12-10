import { Show, createUniqueId } from "solid-js";

export default function Switch(props: {
  label: string;
  /// One line saying what the setting does or costs. A bare label is enough only when the
  /// label already says it all.
  description?: string;
  checked: boolean;
  disabled?: boolean;
  onChange: (value: boolean) => void;
}) {
  const descriptionId = createUniqueId();
  return (
    <div
      class="flex items-center justify-between gap-3 rounded-lg border border-line bg-surface/60 px-3.5 py-2.5 text-xs transition-colors duration-[var(--motion-tap)] ease-[var(--ease-tap)] hover:bg-surface"
      classList={{ "opacity-50 pointer-events-none": props.disabled }}
    >
      <span class="flex-1">
        <span class="block font-medium text-foreground">{props.label}</span>
        <Show when={props.description}>
          <span id={descriptionId} class="mt-0.5 block text-[11px] leading-snug text-muted">{props.description}</span>
        </Show>
      </span>
      <button
        type="button"
        role="switch"
        aria-checked={props.checked}
        aria-label={props.label}
        aria-describedby={props.description ? descriptionId : undefined}
        disabled={props.disabled}
        class="focus-ring switch-track shrink-0"
        classList={{
          "bg-signal border-transparent": props.checked,
          "bg-raised border-line": !props.checked,
        }}
        onClick={() => props.onChange(!props.checked)}
      >
        {/* Size, seat and travel come from .switch-track's derived custom properties; the knob
            carries only its colour, which differs between the two states. */}
        <span class="switch-knob bg-white shadow-sm" classList={{ "bg-foreground/80": !props.checked }} />
      </button>
    </div>
  );
}
