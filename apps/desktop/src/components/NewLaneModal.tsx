import { Show, createSignal, onMount } from "solid-js";

import type { AgentChoice, Repo } from "../bindings";
import { fetchAgentChoices, pickDefaultAgent } from "../ipc/agentChoices";
import { translateError, type TranslatedError } from "../ipc/errors";
import { daemonCall } from "../ipc/rpc";
import Select from "./controls/Select";
import Switch from "./controls/Switch";
import { AgentIcon } from "./icons";
import Modal from "./Modal";

export default function NewLaneModal(props: {
  repos: Repo[];
  initialRepoId?: number;
  onClose: () => void;
  onDone: (laneId: number) => Promise<void>;
}) {
  const [repoId, setRepoId] = createSignal(props.initialRepoId ?? props.repos[0]?.id ?? 0);
  const [branch, setBranch] = createSignal("");
  const [source, setSource] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const [error, setError] = createSignal<TranslatedError | null>(null);
  // A lane with no agent is a half-finished job: the next thing the operator does is open the
  // Spawn dialog. So the agent can be started from here, in the same step.
  const [choices, setChoices] = createSignal<AgentChoice[]>([]);
  const [startAgent, setStartAgent] = createSignal(true);
  const [agent, setAgent] = createSignal("");
  const [task, setTask] = createSignal("");
  // Set once the lane exists. If the agent then fails to start, a retry must not create a
  // second lane.
  const [createdLaneId, setCreatedLaneId] = createSignal<number | null>(null);

  onMount(() => {
    void fetchAgentChoices()
      .then((detected) => {
        const list = detected ?? [];
        setChoices(list);
        setAgent(list.length ? pickDefaultAgent(list) : "");
      })
      // No agent list is not an error for creating a lane; the option just is not offered.
      .catch(() => setChoices([]));
  });

  const willStartAgent = () => startAgent() && choices().length > 0 && Boolean(agent());

  async function create() {
    if (!branch().trim() || !repoId()) return;
    setBusy(true);
    setError(null);
    try {
      let laneId = createdLaneId();
      if (laneId === null) {
        const lane = await daemonCall("lane.create", {
          repo_id: repoId(),
          branch: branch().trim(),
          source_branch: source().trim() || undefined,
        });
        laneId = lane.id;
        setCreatedLaneId(laneId);
        await props.onDone(laneId);
      }
      if (willStartAgent()) {
        try {
          await daemonCall("agent.spawn", { lane_id: laneId, agent: agent(), task: task().trim() || undefined });
          await props.onDone(laneId);
        } catch (cause) {
          const failure = translateError(cause, { agent: agent() });
          setError({ ...failure, friendly: `The lane was created, but ${agent()} did not start. ${failure.friendly}` });
          return;
        }
      }
      props.onClose();
    } catch (cause) {
      setError(translateError(cause, { binary: "git" }));
    } finally {
      setBusy(false);
    }
  }

  return (
    <Modal
      title="New lane"
      subtitle="Creates an isolated git worktree and branch for development."
      onClose={props.onClose}
      footer={
        <>
          <button
            type="button"
            class="focus-ring rounded-lg border border-line bg-surface px-3.5 py-1.5 text-xs font-medium text-muted transition-colors hover:bg-raised hover:text-foreground"
            onClick={props.onClose}
          >
            Cancel
          </button>
          <button
            type="button"
            class="focus-ring rounded-lg bg-signal px-4 py-1.5 text-xs font-semibold text-background transition-colors hover:bg-signal/90 disabled:opacity-50"
            disabled={busy() || !branch().trim() || !repoId()}
            onClick={() => void create()}
          >
            {busy()
              ? createdLaneId() !== null ? "Starting…" : "Creating…"
              : createdLaneId() !== null ? "Retry agent" : willStartAgent() ? "Create lane and start agent" : "Create lane"}
          </button>
        </>
      }
    >
      <div class="space-y-4">
        <Select
          label="Repository"
          value={String(repoId())}
          options={props.repos.map((r) => ({ value: String(r.id), label: r.name }))}
          onChange={(val) => setRepoId(Number(val))}
        />
        <label class="block">
          <span class="section-label">New branch name</span>
          <input
            class="focus-ring mt-1.5 h-9 w-full rounded-lg border border-line bg-surface px-3 font-mono text-xs text-foreground outline-none placeholder:text-muted"
            value={branch()}
            placeholder="feature/my-change"
            onInput={(event) => setBranch(event.currentTarget.value)}
          />
        </label>
        <label class="block">
          <span class="section-label">Source branch (optional)</span>
          <input
            class="focus-ring mt-1.5 h-9 w-full rounded-lg border border-line bg-surface px-3 font-mono text-xs text-foreground outline-none placeholder:text-muted"
            value={source()}
            placeholder="defaults to current branch"
            onInput={(event) => setSource(event.currentTarget.value)}
          />
        </label>
        <Show when={choices().length > 0}>
          <div class="space-y-3 border-t border-line/70 pt-4">
            <Switch
              label="Start an agent in the new lane"
              description="Off creates the worktree only. You can start an agent or a shell there later."
              checked={startAgent()}
              onChange={setStartAgent}
            />
            <Show when={startAgent()}>
              <Select
                label="Agent"
                value={agent()}
                options={choices().map((choice) => ({
                  value: choice.name,
                  label: choice.name,
                  icon: <AgentIcon agent={choice.name} size={12} />,
                }))}
                onChange={setAgent}
              />
              <label class="block">
                <span class="section-label">First task (optional)</span>
                <textarea
                  class="focus-ring mt-1.5 min-h-16 w-full resize-y rounded-lg border border-line bg-surface px-3 py-2 text-xs text-foreground outline-none placeholder:text-muted"
                  value={task()}
                  placeholder="Describe what this agent should start on"
                  onInput={(event) => setTask(event.currentTarget.value)}
                />
              </label>
            </Show>
          </div>
        </Show>
        <Show when={error()}>
          {(err) => (
            <div class="rounded-xl border border-fault/30 bg-fault/8 p-3 text-xs text-fault space-y-1.5">
              <div class="flex items-start gap-2">
                <span class="mt-0.5 inline-block h-1.5 w-1.5 shrink-0 rounded-full bg-fault" />
                <p class="flex-1 font-medium leading-snug">{err().friendly}</p>
              </div>
              <Show when={err().raw && err().raw !== err().friendly}>
                <details class="group mt-1 pt-1 border-t border-fault/20">
                  <summary class="cursor-pointer select-none text-[11px] font-normal text-fault/75 hover:text-fault transition-colors outline-none">
                    Technical details
                  </summary>
                  <pre class="mt-1 max-h-24 overflow-x-auto whitespace-pre-wrap rounded bg-background/50 p-2 font-mono text-[10px] text-muted">
                    {err().raw}
                  </pre>
                </details>
              </Show>
            </div>
          )}
        </Show>
      </div>
    </Modal>
  );
}
