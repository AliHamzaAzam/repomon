import { cleanup, fireEvent, render, screen, waitFor } from "@solidjs/testing-library";
import { afterEach, describe, expect, it, vi } from "vitest";
import MarkdownPreview from "./MarkdownPreview";
import MarkdownRenderer, { resetLoadedRemoteImagesForTests } from "./MarkdownRenderer";
import { parseMarkdown } from "./parser";

const invokeMock = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({
  invoke: (command: string, args: unknown) => invokeMock(command, args),
}));

const openUrlMock = vi.fn().mockResolvedValue(undefined);
vi.mock("@tauri-apps/plugin-opener", () => ({
  openUrl: (url: string) => openUrlMock(url),
}));

const daemonCallMock = vi.fn().mockResolvedValue({
  mime: "image/png",
  base64: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=",
  size: 68,
});
vi.mock("../../ipc/rpc", () => ({
  daemonCall: (method: string, params: unknown) => daemonCallMock(method, params),
}));

afterEach(() => {
  cleanup();
  invokeMock.mockReset();
  resetLoadedRemoteImagesForTests();
  openUrlMock.mockReset();
  openUrlMock.mockResolvedValue(undefined);
  daemonCallMock.mockReset();
  daemonCallMock.mockResolvedValue({
    mime: "image/png",
    base64: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=",
    size: 68,
  });
});

const FIXTURE_MARKDOWN = `
# Main Document Title

This is an introductory paragraph with **bold text**, *italic text*, ***bold and italic***, and ~~strikethrough text~~.
Here is some inline \`const answer = 42;\` code.

## Section Level 2

### Section Level 3

#### Section Level 4

##### Section Level 5

###### Section Level 6

> This is a blockquote.
> > And this is a nested blockquote.

---

### Lists and Tasks

- [ ] Incomplete task item
- [x] Completed task item
- Regular unordered item 1
- Regular unordered item 2

1. First ordered item
2. Second ordered item

### Fenced Code Blocks

\`\`\`rust
fn calculate_metrics(count: usize) -> usize {
    count * 2
}
\`\`\`

\`\`\`unknownlang
plain text code block
\`\`\`

### Links and Media

Visit [Repomon Project](https://github.com/example/repomon) or [Local Section](#section-level-2).

![Remote Graphic](https://example.com/logo.png "Remote Logo")
![Local Diagram](./assets/diagram.png "Local Diagram")

### Data Table

| Feature | Support | Priority |
| :--- | :---: | ---: |
| Editor | Full | High |
| Preview | Full | Medium |

### Security Edge Case

<script>alert('xss')</script>
<img src="x" onerror="window.pwned=true" />
`;

describe("MarkdownRenderer & MarkdownPreview", () => {
  it("renders all fixture elements without error", async () => {
    daemonCallMock.mockResolvedValue({
      mime: "image/png",
      base64: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=",
      size: 68,
    });

    const parsed = parseMarkdown(FIXTURE_MARKDOWN);
    const { container } = render(() => (
      <MarkdownRenderer
        ast={parsed.ast}
        filePath="docs/guide.md"
        laneId={1}
      />
    ));

    expect(screen.getByRole("heading", { level: 1 }).textContent).toContain("Main Document Title");
    expect(screen.getByRole("heading", { level: 2 }).textContent).toContain("Section Level 2");
    expect(screen.getAllByRole("heading", { level: 3 }).length).toBeGreaterThan(0);
    expect(screen.getByRole("heading", { level: 4 }).textContent).toContain("Section Level 4");
    expect(screen.getByRole("heading", { level: 5 }).textContent).toContain("Section Level 5");
    expect(screen.getByRole("heading", { level: 6 }).textContent).toContain("Section Level 6");

    const h1 = screen.getByRole("heading", { level: 1 });
    expect(h1.id).toBe("main-document-title");
    expect(h1.getAttribute("data-heading-line")).toBeTruthy();

    const h2 = screen.getByRole("heading", { level: 2 });
    expect(h2.id).toBe("section-level-2");

    expect(container.querySelector("strong")?.textContent).toBe("bold text");
    expect(container.querySelector("em")?.textContent).toBe("italic text");
    expect(container.querySelector("del")?.textContent).toBe("strikethrough text");
    expect(container.querySelector("code")?.textContent).toContain("const answer = 42;");

    const bq = container.querySelector("blockquote");
    expect(bq).toBeTruthy();
    expect(bq?.textContent).toContain("This is a blockquote");

    expect(container.querySelector("hr")).toBeTruthy();

    const checkboxes = container.querySelectorAll<HTMLInputElement>("input[type='checkbox']");
    expect(checkboxes.length).toBe(2);
    expect(checkboxes[0].checked).toBe(false);
    expect(checkboxes[0].disabled).toBe(true);
    expect(checkboxes[1].checked).toBe(true);
    expect(checkboxes[1].disabled).toBe(true);

    expect(container.querySelector("ul")).toBeTruthy();
    expect(container.querySelector("ol")).toBeTruthy();

    const table = container.querySelector("table");
    expect(table).toBeTruthy();
    const ths = table?.querySelectorAll("th");
    expect(ths?.length).toBe(3);
    expect(ths?.[0].textContent).toBe("Feature");
    expect(ths?.[0].className).toContain("text-left");
    expect(ths?.[1].className).toContain("text-center");
    expect(ths?.[2].className).toContain("text-right");

    const extLink = screen.getByText("Repomon Project");
    fireEvent.click(extLink);
    expect(openUrlMock).toHaveBeenCalledWith("https://github.com/example/repomon");

    await waitFor(() => {
      expect(daemonCallMock).toHaveBeenCalledWith("file.read_raw", {
        lane_id: 1,
        path: "docs/assets/diagram.png",
      });
    });

    // Sanitization: script and onerror image are plain text, not executable DOM elements
    expect(container.querySelectorAll("script").length).toBe(0);
    expect(container.textContent).toContain("<script>alert('xss')</script>");
    expect(container.textContent).toContain('<img src="x" onerror="window.pwned=true" />');
  });

  it("handles MarkdownPreview nearestHeading scrolling smoothly", () => {
    const scrollIntoViewMock = vi.fn();
    window.HTMLElement.prototype.scrollIntoView = scrollIntoViewMock;

    const { container } = render(() => (
      <MarkdownPreview
        content={FIXTURE_MARKDOWN}
        filePath="docs/guide.md"
        laneId={1}
        nearestHeading="section-level-2"
      />
    ));

    expect(container.querySelector("[data-testid='markdown-preview']")).toBeTruthy();
    expect(scrollIntoViewMock).toHaveBeenCalled();
  });
});


it("preserves poem hard breaks and leaves soft wrapping as a space", () => {
  const { ast } = parseMarkdown("A line of verse,  \nAnother line.\\\nOne last line.\nA soft wrap.");
  const { container } = render(() => <MarkdownRenderer ast={ast} />);
  expect(container.querySelectorAll("p br")).toHaveLength(2);
  expect(container.querySelector("p")).toHaveTextContent("One last line. A soft wrap.");
});

const PNG_BASE64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
const renderMarkdown = (markdown: string, props: { filePath?: string; laneId?: number; onNavigateHeading?: (slug: string) => void } = {}) =>
  render(() => <MarkdownRenderer ast={parseMarkdown(markdown).ast} {...props} />);

describe("remote images", () => {
  const REMOTE = "![Chart](https://attacker.example/p.png?d=c2VjcmV0 \"hover\")";

  it("are never requested just by being rendered", async () => {
    const { container } = renderMarkdown(REMOTE, { laneId: 1, filePath: "docs/guide.md" });
    // No element that would make the webview fetch, and no request through the host or daemon.
    expect(container.querySelector("img")).toBeNull();
    expect(container.innerHTML).not.toContain("attacker.example/p.png\"");
    await Promise.resolve();
    expect(invokeMock).not.toHaveBeenCalled();
    expect(daemonCallMock).not.toHaveBeenCalled();
    // The placeholder says where the image is and offers to load this one.
    expect(screen.getByText("Chart")).toBeInTheDocument();
    expect(screen.getByText("attacker.example")).toBeInTheDocument();
    const load = screen.getByRole("button", { name: "Load image from attacker.example" });
    expect(load).toHaveTextContent("Load image");
    expect(load).toHaveAttribute("title", "https://attacker.example/p.png?d=c2VjcmV0");
  });

  it("load one image through the host when asked, and show its bytes", async () => {
    invokeMock.mockResolvedValue({ mime: "image/png", base64: PNG_BASE64 });
    const { container } = renderMarkdown(`${REMOTE}\n\n![Other](https://other.example/b.png)`);
    fireEvent.click(screen.getByRole("button", { name: "Load image from attacker.example" }));
    expect(invokeMock).toHaveBeenCalledTimes(1);
    expect(invokeMock).toHaveBeenCalledWith("load_remote_image", { url: "https://attacker.example/p.png?d=c2VjcmV0" });
    await waitFor(() => expect(container.querySelector("img")).not.toBeNull());
    const img = container.querySelector("img")!;
    expect(img.getAttribute("src")).toBe(`data:image/png;base64,${PNG_BASE64}`);
    expect(img).toHaveAttribute("alt", "Chart");
    // The other image was not asked for and stays a placeholder.
    expect(container.querySelectorAll("img")).toHaveLength(1);
    expect(screen.getByRole("button", { name: "Load image from other.example" })).toBeInTheDocument();
  });

  it("stay loaded when the same text is rendered again, as a streaming reply is", async () => {
    invokeMock.mockResolvedValue({ mime: "image/png", base64: PNG_BASE64 });
    const first = renderMarkdown(REMOTE);
    fireEvent.click(screen.getByRole("button", { name: "Load image from attacker.example" }));
    await waitFor(() => expect(first.container.querySelector("img")).not.toBeNull());
    first.unmount();
    const second = renderMarkdown(REMOTE);
    expect(second.container.querySelector("img")?.getAttribute("src")).toBe(`data:image/png;base64,${PNG_BASE64}`);
    expect(invokeMock).toHaveBeenCalledTimes(1);
  });

  it("say so when the image cannot be loaded, and can be tried again", async () => {
    invokeMock.mockRejectedValue("The address did not return an image.");
    const { container } = renderMarkdown(REMOTE);
    fireEvent.click(screen.getByRole("button", { name: "Load image from attacker.example" }));
    await waitFor(() => expect(screen.getByText("(failed to load)")).toBeInTheDocument());
    expect(container.querySelector("img")).toBeNull();
    expect(screen.getByRole("button", { name: "Load image from attacker.example" })).toBeInTheDocument();
  });

  it("refuse bytes the host labels as anything but a raster image", async () => {
    invokeMock.mockResolvedValue({ mime: "image/svg+xml", base64: "PHN2Zy8+" });
    const { container } = renderMarkdown(REMOTE);
    fireEvent.click(screen.getByRole("button", { name: "Load image from attacker.example" }));
    await waitFor(() => expect(screen.getByText("(failed to load)")).toBeInTheDocument());
    expect(container.querySelector("img")).toBeNull();
  });
});

describe("embedded and local images", () => {
  it("show an embedded raster image at once", () => {
    const { container } = renderMarkdown(`![Dot](data:image/png;base64,${PNG_BASE64})`);
    expect(container.querySelector("img")?.getAttribute("src")).toBe(`data:image/png;base64,${PNG_BASE64}`);
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it("never hand an embedded SVG, a page or another scheme to an image element", () => {
    const { container } = renderMarkdown(
      [
        "![a](data:image/svg+xml;base64,PHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciLz4=)",
        "![b](data:text/html;base64,PHNjcmlwdD5hbGVydCgxKTwvc2NyaXB0Pg==)",
        "![c](file:///etc/passwd)",
        "![d](blob:tauri://localhost/5f0c)",
        "![e](javascript:alert`1`)",
        "![f](asset://localhost/etc/passwd)",
      ].join("\n\n"),
      { laneId: 1, filePath: "docs/guide.md" },
    );
    expect(container.querySelectorAll("img")).toHaveLength(0);
    expect(screen.getAllByText("(failed to load)")).toHaveLength(6);
    expect(screen.queryByRole("button")).toBeNull();
    expect(invokeMock).not.toHaveBeenCalled();
    expect(daemonCallMock).not.toHaveBeenCalled();
  });

  it("still read a relative image from the lane through the daemon", async () => {
    const { container } = renderMarkdown("![Local Diagram](../shared/diagram.png)", { laneId: 7, filePath: "docs/guide.md" });
    await waitFor(() =>
      expect(daemonCallMock).toHaveBeenCalledWith("file.read_raw", { lane_id: 7, path: "shared/diagram.png" }),
    );
    await waitFor(() => expect(container.querySelector("img")).not.toBeNull());
    expect(container.querySelector("img")?.getAttribute("src")).toMatch(/^data:image\/png;base64,/);
    expect(invokeMock).not.toHaveBeenCalled();
  });
});

describe("links", () => {
  it("carry no href, so the webview has nothing to navigate to or offer in its menu", () => {
    const { container } = renderMarkdown(
      "[Repo](https://github.com/example/repomon) and [mail](mailto:someone@example.com) and [top](#intro)",
    );
    expect(container.querySelector("a")).toBeNull();
    expect(container.querySelector("[href]")).toBeNull();
    const links = screen.getAllByRole("link");
    expect(links).toHaveLength(3);
    for (const link of links) expect(link).toHaveAttribute("tabindex", "0");
    expect(links[0]).toHaveAttribute("data-href", "https://github.com/example/repomon");
  });

  it("open on click and on Enter, in the parsed form", () => {
    renderMarkdown("[Repo](HTTPS://GitHub.com/example/repomon)");
    const link = screen.getByRole("link", { name: "Repo" });
    fireEvent.click(link);
    expect(openUrlMock).toHaveBeenLastCalledWith("https://github.com/example/repomon");
    fireEvent.keyDown(link, { key: "Enter" });
    expect(openUrlMock).toHaveBeenCalledTimes(2);
    fireEvent.keyDown(link, { key: " " });
    fireEvent.keyDown(link, { key: "a" });
    expect(openUrlMock).toHaveBeenCalledTimes(2);
  });

  it("open mail links and nothing else outside the web", () => {
    renderMarkdown("[write](mailto:someone@example.com)");
    fireEvent.click(screen.getByRole("link", { name: "write" }));
    expect(openUrlMock).toHaveBeenCalledWith("mailto:someone@example.com");
  });

  it("show the real destination as the tooltip, never the title the document supplied", () => {
    renderMarkdown('[Sign in](https://evil.example/login "https://github.com/login")');
    const link = screen.getByRole("link", { name: "Sign in" });
    expect(link).toHaveAttribute("title", "https://evil.example/login");
    expect(document.body.innerHTML).not.toContain("https://github.com/login");
  });

  it("spell out the real host when the visible text names a different one", () => {
    renderMarkdown('[https://github.com/org/repo](https://evil.example/login "https://github.com/org/repo")');
    const link = screen.getByRole("link");
    expect(link).toHaveTextContent("https://github.com/org/repo(opens evil.example)");
    expect(link).toHaveAttribute("title", "https://evil.example/login");
    fireEvent.click(link);
    expect(openUrlMock).toHaveBeenCalledWith("https://evil.example/login");
  });

  it("add nothing when the text names the same site or is ordinary words", () => {
    const { container } = renderMarkdown(
      "[github.com/example](https://github.com/example) and [the repository](https://github.com/example/repomon)",
    );
    expect(container.textContent).not.toContain("(opens");
  });

  it("render a refused address as plain text that does nothing", () => {
    const { container } = renderMarkdown(
      [
        "[one](java\nscript:alert`1`)",
        "[two](file:///etc/passwd)",
        "[three](data:text/html;base64,PGI+eDwvYj4=)",
        "[four](./relative.md)",
        "[five](https://github.com@evil.example/)",
        "[six](tel:+15551234567)",
      ].join(" "),
    );
    expect(screen.queryByRole("link")).toBeNull();
    expect(container.querySelector("[tabindex]")).toBeNull();
    for (const text of ["one", "two", "three", "four", "five", "six"]) {
      const element = screen.getByText(text);
      fireEvent.click(element);
      fireEvent.keyDown(element, { key: "Enter" });
    }
    expect(openUrlMock).not.toHaveBeenCalled();
    expect(container.innerHTML).not.toContain("script:");
    expect(container.innerHTML).not.toContain("/etc/passwd");
  });

  it("scroll to a heading for an in-document link without leaving the app", () => {
    const scrollIntoView = vi.fn();
    window.HTMLElement.prototype.scrollIntoView = scrollIntoView;
    const onNavigateHeading = vi.fn();
    renderMarkdown("# Intro\n\n[Back to top](#intro)", { onNavigateHeading });
    const link = screen.getByRole("link", { name: "Back to top" });
    expect(link).toHaveAttribute("title", "#intro");
    fireEvent.keyDown(link, { key: "Enter" });
    expect(onNavigateHeading).toHaveBeenCalledWith("intro");
    expect(scrollIntoView).toHaveBeenCalled();
    expect(openUrlMock).not.toHaveBeenCalled();
  });
});
