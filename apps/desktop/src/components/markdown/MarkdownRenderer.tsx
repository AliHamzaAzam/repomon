import {
  createEffect,
  createMemo,
  createSignal,
  For,
  onCleanup,
  Show,
  type JSX,
} from "solid-js";
import { invoke } from "@tauri-apps/api/core";
import { openUrl } from "@tauri-apps/plugin-opener";
import { daemonCall } from "../../ipc/rpc";
import { classifyImageSource, misleadingHost, resolveLink } from "./links";
import MiniCodeBlock from "./MiniCodeBlock";
import {
  type Alignment,
  type BlockNode,
  type HeadingNode,
  type InlineNode,
  type LinkNode,
  type ListItemNode,
  type ListNode,
  type TableNode,
} from "./parser";

export interface MarkdownRendererProps {
  ast: BlockNode[];
  filePath?: string;
  laneId?: number;
  onNavigateHeading?: (slug: string) => void;
}

export function resolveRelativePath(baseFile: string, relativePath: string): string {
  if (relativePath.startsWith("/")) {
    return relativePath.replace(/^\/+/, "");
  }
  const dirParts = baseFile.split("/").slice(0, -1);
  const relParts = relativePath.split("/");
  for (const part of relParts) {
    if (part === "." || part === "") continue;
    if (part === "..") {
      dirParts.pop();
    } else {
      dirParts.push(part);
    }
  }
  return dirParts.join("/");
}

/** The readable text inside a link, without its formatting. */
function inlineText(nodes: InlineNode[]): string {
  return nodes
    .map((node) => {
      switch (node.type) {
        case "text":
          return node.text;
        case "inlineCode":
          return node.code;
        case "image":
          return node.alt;
        case "hardBreak":
          return " ";
        default:
          return inlineText(node.children);
      }
    })
    .join("");
}

// Web images the user already asked for, by address. A streaming reply is parsed again on every
// frame and its image components are rebuilt each time; without this a loaded image would fall
// back to its placeholder at the next token. Bounded in count and size, and cleared on restart.
const LOADED_REMOTE_LIMIT = 16;
const LOADED_REMOTE_MAX_CHARS = 4 * 1024 * 1024;
const loadedRemoteImages = new Map<string, string>();

function rememberRemoteImage(href: string, uri: string) {
  if (uri.length > LOADED_REMOTE_MAX_CHARS) return;
  loadedRemoteImages.delete(href);
  loadedRemoteImages.set(href, uri);
  while (loadedRemoteImages.size > LOADED_REMOTE_LIMIT) {
    loadedRemoteImages.delete(loadedRemoteImages.keys().next().value as string);
  }
}

/** Test seam: forget every image loaded in this session. */
export function resetLoadedRemoteImagesForTests() {
  loadedRemoteImages.clear();
}

type ImageState =
  | { status: "loading" }
  | { status: "ready"; uri: string }
  | { status: "failed" }
  /** A web image nobody has asked for yet. Showing it would be a request to someone's server. */
  | { status: "remote"; href: string; host: string; failed: boolean };

function LocalImage(props: {
  src: string;
  alt: string;
  title?: string;
  baseFile?: string;
  laneId?: number;
}) {
  const [state, setState] = createSignal<ImageState>({ status: "loading" });
  let requestToken = 0;

  createEffect(() => {
    const source = classifyImageSource(props.src);
    const laneId = props.laneId;
    const baseFile = props.baseFile;
    const token = ++requestToken;

    if (source.kind === "remote") {
      const loaded = loadedRemoteImages.get(source.href);
      setState(
        loaded
          ? { status: "ready", uri: loaded }
          : { status: "remote", href: source.href, host: source.host, failed: false },
      );
      return;
    }
    if (source.kind === "data") {
      setState({ status: "ready", uri: source.uri });
      return;
    }
    if (source.kind === "blocked" || laneId === undefined || !baseFile) {
      setState({ status: "failed" });
      return;
    }

    setState({ status: "loading" });
    const resolved = resolveRelativePath(baseFile, source.path);
    daemonCall("file.read_raw", { lane_id: laneId, path: resolved })
      .then((res) => {
        if (token !== requestToken) return;
        setState({ status: "ready", uri: `data:${res.mime};base64,${res.base64}` });
      })
      .catch(() => {
        if (token !== requestToken) return;
        setState({ status: "failed" });
      });
  });

  onCleanup(() => {
    requestToken++;
  });

  // The webview may not reach the web at all, so the host fetches the one image that was asked
  // for and hands back its bytes. Nothing leaves the machine until this runs.
  function loadRemote(href: string, host: string) {
    const token = ++requestToken;
    setState({ status: "loading" });
    invoke<{ mime: string; base64: string } | null>("load_remote_image", { url: href })
      .then((image) => {
        if (token !== requestToken) return;
        const loaded = image ? classifyImageSource(`data:${image.mime};base64,${image.base64}`) : null;
        if (loaded?.kind === "data") {
          rememberRemoteImage(href, loaded.uri);
          setState({ status: "ready", uri: loaded.uri });
        } else {
          setState({ status: "remote", href, host, failed: true });
        }
      })
      .catch(() => {
        if (token !== requestToken) return;
        setState({ status: "remote", href, host, failed: true });
      });
  }

  const ready = () => {
    const current = state();
    return current.status === "ready" ? current : undefined;
  };
  const remote = () => {
    const current = state();
    return current.status === "remote" ? current : undefined;
  };

  return (
    <span class="my-2 inline-block max-w-full">
      <Show
        when={ready()}
        fallback={
          <span class="inline-flex max-w-full items-center gap-1.5 rounded border border-line bg-raised/30 px-2 py-1 text-xs text-muted">
            <svg
              class="size-3.5 shrink-0"
              viewBox="0 0 24 24"
              fill="none"
              stroke="currentColor"
              stroke-width="2"
              stroke-linecap="round"
              stroke-linejoin="round"
              aria-hidden="true"
            >
              <rect width="18" height="18" x="3" y="3" rx="2" ry="2" />
              <circle cx="9" cy="9" r="2" />
              <path d="m21 15-3.086-3.086a2 2 0 0 0-2.828 0L6 21" />
            </svg>
            <Show when={remote()} fallback={<span class="min-w-0 truncate">{props.alt || props.src}</span>}>
              {(pending) => (
                <>
                  <span class="min-w-0 truncate">{props.alt || "Image"}</span>
                  <span class="shrink-0 font-mono text-[10px]">{pending().host}</span>
                  <button
                    type="button"
                    class="focus-ring shrink-0 rounded border border-line bg-surface px-2 py-0.5 text-[11px] font-medium text-muted transition-colors hover:bg-raised hover:text-foreground"
                    title={pending().href}
                    aria-label={`Load image from ${pending().host}`}
                    onClick={() => loadRemote(pending().href, pending().host)}
                  >
                    Load image
                  </button>
                </>
              )}
            </Show>
            <Show when={state().status === "failed" || remote()?.failed}>
              <span class="shrink-0 text-fault font-mono text-[10px]">(failed to load)</span>
            </Show>
          </span>
        }
      >
        {(image) => (
          <img
            src={image().uri}
            alt={props.alt}
            title={props.title}
            class="max-h-[500px] max-w-full rounded border border-line object-contain"
          />
        )}
      </Show>
    </span>
  );
}

const LINK_CLASS =
  "cursor-pointer text-accent underline decoration-accent/40 underline-offset-2 transition-colors hover:decoration-accent";

/**
 * A link that is not a real one. The address never reaches an `href`: the webview has nothing to
 * follow, its context menu has no "Open Link" to offer, and a drag carries no URL. Activation is
 * ours alone, by click or Enter, and opens the parsed address in the system browser. The tooltip
 * is the true destination, never the title the document supplied, and when the visible text
 * names one host while the link goes to another, the real one is spelled out beside it.
 */
function MarkdownLink(props: {
  node: LinkNode;
  filePath?: string;
  laneId?: number;
  onNavigateHeading?: (slug: string) => void;
}) {
  const target = createMemo(() => resolveLink(props.node.url));
  const mismatch = createMemo(() => misleadingHost(inlineText(props.node.children), target()));
  const children = () => (
    <For each={props.node.children}>
      {(child) => (
        <RenderInline
          node={child}
          filePath={props.filePath}
          laneId={props.laneId}
          onNavigateHeading={props.onNavigateHeading}
        />
      )}
    </For>
  );

  function activate() {
    const destination = target();
    if (destination.kind === "fragment") {
      props.onNavigateHeading?.(destination.slug);
      document.getElementById(destination.slug)?.scrollIntoView({ behavior: "smooth", block: "start" });
      return;
    }
    if (destination.kind !== "external") return;
    void Promise.resolve(openUrl(destination.href)).catch(() => {
      // Ignore external opener failures
    });
  }

  const tooltip = () => {
    const destination = target();
    if (destination.kind === "external") return destination.label;
    return destination.kind === "fragment" ? `#${destination.slug}` : undefined;
  };

  return (
    <Show when={target().kind !== "blocked"} fallback={<span>{children()}</span>}>
      <span
        role="link"
        tabIndex={0}
        class={`focus-ring rounded ${LINK_CLASS}`}
        title={tooltip()}
        data-href={tooltip()}
        onClick={(event) => {
          event.preventDefault();
          activate();
        }}
        onKeyDown={(event) => {
          if (event.key !== "Enter") return;
          event.preventDefault();
          activate();
        }}
      >
        {children()}
        <Show when={mismatch()}>
          {(host) => <span class="ml-1 inline-block font-mono text-[10px] text-muted">(opens {host()})</span>}
        </Show>
      </span>
    </Show>
  );
}

function RenderInline(props: {
  node: InlineNode;
  filePath?: string;
  laneId?: number;
  onNavigateHeading?: (slug: string) => void;
}): JSX.Element {
  const node = props.node;

  switch (node.type) {
    case "hardBreak":
      return <br />;
    case "text":
      return <>{node.text}</>;

    case "bold":
      return (
        <strong class="font-semibold text-foreground">
          <For each={node.children}>
            {(child) => (
              <RenderInline
                node={child}
                filePath={props.filePath}
                laneId={props.laneId}
                onNavigateHeading={props.onNavigateHeading}
              />
            )}
          </For>
        </strong>
      );

    case "italic":
      return (
        <em class="italic text-foreground/95">
          <For each={node.children}>
            {(child) => (
              <RenderInline
                node={child}
                filePath={props.filePath}
                laneId={props.laneId}
                onNavigateHeading={props.onNavigateHeading}
              />
            )}
          </For>
        </em>
      );

    case "boldItalic":
      return (
        <strong class="font-semibold italic text-foreground">
          <For each={node.children}>
            {(child) => (
              <RenderInline
                node={child}
                filePath={props.filePath}
                laneId={props.laneId}
                onNavigateHeading={props.onNavigateHeading}
              />
            )}
          </For>
        </strong>
      );

    case "strikethrough":
      return (
        <del class="line-through text-muted">
          <For each={node.children}>
            {(child) => (
              <RenderInline
                node={child}
                filePath={props.filePath}
                laneId={props.laneId}
                onNavigateHeading={props.onNavigateHeading}
              />
            )}
          </For>
        </del>
      );

    case "inlineCode":
      return (
        <code class="rounded border border-line/60 bg-raised/60 px-1 py-0.5 font-mono text-[11px] text-accent">
          {node.code}
        </code>
      );

    case "link":
      return (
        <MarkdownLink
          node={node}
          filePath={props.filePath}
          laneId={props.laneId}
          onNavigateHeading={props.onNavigateHeading}
        />
      );

    case "image":
      return (
        <LocalImage
          src={node.src}
          alt={node.alt}
          title={node.title}
          baseFile={props.filePath}
          laneId={props.laneId}
        />
      );

    default:
      return null;
  }
}

function RenderHeading(props: {
  node: HeadingNode;
  filePath?: string;
  laneId?: number;
  onNavigateHeading?: (slug: string) => void;
}) {
  const node = props.node;

  const inner = (
    <For each={node.children}>
      {(child) => (
        <RenderInline
          node={child}
          filePath={props.filePath}
          laneId={props.laneId}
          onNavigateHeading={props.onNavigateHeading}
        />
      )}
    </For>
  );

  switch (node.level) {
    case 1:
      return (
        <h1
          id={node.slug}
          data-heading-line={node.line}
          class="mb-4 mt-6 border-b border-line pb-2 text-2xl font-bold tracking-tight text-foreground"
        >
          {inner}
        </h1>
      );
    case 2:
      return (
        <h2
          id={node.slug}
          data-heading-line={node.line}
          class="mb-3 mt-5 border-b border-line/60 pb-1.5 text-xl font-semibold tracking-tight text-foreground"
        >
          {inner}
        </h2>
      );
    case 3:
      return (
        <h3
          id={node.slug}
          data-heading-line={node.line}
          class="mb-2 mt-4 text-lg font-semibold text-foreground"
        >
          {inner}
        </h3>
      );
    case 4:
      return (
        <h4
          id={node.slug}
          data-heading-line={node.line}
          class="mb-2 mt-3 text-base font-medium text-foreground"
        >
          {inner}
        </h4>
      );
    case 5:
      return (
        <h5
          id={node.slug}
          data-heading-line={node.line}
          class="mb-1 mt-2 text-sm font-medium text-foreground"
        >
          {inner}
        </h5>
      );
    case 6:
      return (
        <h6
          id={node.slug}
          data-heading-line={node.line}
          class="mb-1 mt-2 text-xs font-medium uppercase tracking-wider text-muted"
        >
          {inner}
        </h6>
      );
  }
}

function RenderList(props: {
  node: ListNode;
  filePath?: string;
  laneId?: number;
  onNavigateHeading?: (slug: string) => void;
}) {
  const isOrdered = props.node.ordered;

  return (
    <Show
      when={isOrdered}
      fallback={
        <ul class="my-3 ml-6 list-disc space-y-1">
          <For each={props.node.items}>
            {(item) => (
              <RenderListItem
                item={item}
                filePath={props.filePath}
                laneId={props.laneId}
                onNavigateHeading={props.onNavigateHeading}
              />
            )}
          </For>
        </ul>
      }
    >
      <ol
        start={props.node.start ?? 1}
        class="my-3 ml-6 list-decimal space-y-1"
      >
        <For each={props.node.items}>
          {(item) => (
            <RenderListItem
              item={item}
              filePath={props.filePath}
              laneId={props.laneId}
              onNavigateHeading={props.onNavigateHeading}
            />
          )}
        </For>
      </ol>
    </Show>
  );
}

function RenderListItem(props: {
  item: ListItemNode;
  filePath?: string;
  laneId?: number;
  onNavigateHeading?: (slug: string) => void;
}) {
  const isTask = props.item.task !== undefined;

  return (
    <li
      class={
        isTask
          ? "flex list-none items-start gap-2 -ml-5 text-foreground/90"
          : "text-foreground/90 leading-relaxed"
      }
    >
      <Show when={isTask}>
        <input
          type="checkbox"
          checked={props.item.task?.checked}
          disabled
          class="mt-1 size-3.5 rounded border border-line accent-accent"
        />
      </Show>
      <div class="min-w-0 flex-1">
        <For each={props.item.children}>
          {(child) => (
            <RenderInline
              node={child}
              filePath={props.filePath}
              laneId={props.laneId}
              onNavigateHeading={props.onNavigateHeading}
            />
          )}
        </For>
        <Show when={props.item.subList}>
          <RenderList
            node={props.item.subList!}
            filePath={props.filePath}
            laneId={props.laneId}
            onNavigateHeading={props.onNavigateHeading}
          />
        </Show>
      </div>
    </li>
  );
}

function RenderTable(props: {
  node: TableNode;
  filePath?: string;
  laneId?: number;
  onNavigateHeading?: (slug: string) => void;
}) {
  const getAlignClass = (align: Alignment) => {
    if (align === "center") return "text-center";
    if (align === "right") return "text-right";
    return "text-left";
  };

  return (
    <div class="my-4 max-w-full overflow-x-auto rounded-md border border-line">
      <table class="w-full border-collapse text-xs">
        <thead class="border-b border-line bg-surface/80">
          <tr>
            <For each={props.node.headers}>
              {(header, idx) => (
                <th
                  class={`px-3 py-2 font-semibold text-foreground ${getAlignClass(
                    props.node.alignments[idx()]
                  )}`}
                >
                  <For each={header}>
                    {(child) => (
                      <RenderInline
                        node={child}
                        filePath={props.filePath}
                        laneId={props.laneId}
                        onNavigateHeading={props.onNavigateHeading}
                      />
                    )}
                  </For>
                </th>
              )}
            </For>
          </tr>
        </thead>
        <tbody class="divide-y divide-line/40">
          <For each={props.node.rows}>
            {(row) => (
              <tr class="hover:bg-raised/20">
                <For each={row}>
                  {(cell, idx) => (
                    <td
                      class={`px-3 py-2 text-foreground/90 ${getAlignClass(
                        props.node.alignments[idx()]
                      )}`}
                    >
                      <For each={cell}>
                        {(child) => (
                          <RenderInline
                            node={child}
                            filePath={props.filePath}
                            laneId={props.laneId}
                            onNavigateHeading={props.onNavigateHeading}
                          />
                        )}
                      </For>
                    </td>
                  )}
                </For>
              </tr>
            )}
          </For>
        </tbody>
      </table>
    </div>
  );
}

export default function MarkdownRenderer(props: MarkdownRendererProps) {
  return (
    <div class="markdown-body space-y-3 font-sans text-sm text-foreground/90 leading-relaxed">
      <For each={props.ast}>
        {(block) => {
          switch (block.type) {
            case "heading":
              return (
                <RenderHeading
                  node={block}
                  filePath={props.filePath}
                  laneId={props.laneId}
                  onNavigateHeading={props.onNavigateHeading}
                />
              );

            case "paragraph":
              return (
                <p class="leading-relaxed text-foreground/90">
                  <For each={block.children}>
                    {(child) => (
                      <RenderInline
                        node={child}
                        filePath={props.filePath}
                        laneId={props.laneId}
                        onNavigateHeading={props.onNavigateHeading}
                      />
                    )}
                  </For>
                </p>
              );

            case "blockquote":
              return (
                <blockquote class="my-4 border-l-2 border-accent/60 pl-4 italic text-muted">
                  <MarkdownRenderer
                    ast={block.children}
                    filePath={props.filePath}
                    laneId={props.laneId}
                    onNavigateHeading={props.onNavigateHeading}
                  />
                </blockquote>
              );

            case "codeBlock":
              return (
                <MiniCodeBlock
                  code={block.code}
                  language={block.language}
                />
              );

            case "list":
              return (
                <RenderList
                  node={block}
                  filePath={props.filePath}
                  laneId={props.laneId}
                  onNavigateHeading={props.onNavigateHeading}
                />
              );

            case "table":
              return (
                <RenderTable
                  node={block}
                  filePath={props.filePath}
                  laneId={props.laneId}
                  onNavigateHeading={props.onNavigateHeading}
                />
              );

            case "thematicBreak":
              return <hr class="my-6 border-line" />;

            default:
              return null;
          }
        }}
      </For>
    </div>
  );
}
