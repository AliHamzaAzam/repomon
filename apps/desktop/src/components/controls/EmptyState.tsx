import { Show, type JSX } from "solid-js";

/// The one empty state for panels and panes: what is missing, one sentence on why or what to do,
/// and at most a couple of actions. Before this each panel drew its own (a bordered card here,
/// bare centred text there, a line in the top left corner elsewhere), which read as three
/// unfinished screens rather than one finished pattern.
export default function EmptyState(props: {
  /// An icon from the app's own set, drawn at 15px in a quiet tile.
  icon?: JSX.Element;
  title: string;
  detail?: string;
  /// Actions, if the state has a way out.
  children?: JSX.Element;
}) {
  return (
    <div class="empty-state">
      <Show when={props.icon}>
        <span class="empty-state__icon" aria-hidden="true">{props.icon}</span>
      </Show>
      <p class="empty-state__title">{props.title}</p>
      <Show when={props.detail}>
        <p class="empty-state__detail">{props.detail}</p>
      </Show>
      <Show when={props.children}>
        <div class="empty-state__actions">{props.children}</div>
      </Show>
    </div>
  );
}
