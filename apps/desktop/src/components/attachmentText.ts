import { attachmentFromPath, type ChatAttachment } from "./controls/AttachmentChip";

export type AttachmentTextPart = { text: string } | { attachment: ChatAttachment };
/// Who wrote a transcript row, as far as attachments are concerned: a plain yes or no, or the row
/// itself (its `role`, and `mail` when it is fleet mail from another agent).
export type AttachmentAuthor = boolean | { role: string; mail?: unknown };
/// Whether a row is the operator's own message. Only those rows were written by the composer, so
/// only they can carry its "Attached file:" lines. An assistant reply or a mail from another
/// agent that prints the same words is text, however well it imitates the format.
export function isOperatorRow(row: { role: string; mail?: unknown }): boolean {
  return row.role === "user" && !row.mail;
}
// Decode only the exact standalone delivery lines written by our composer. Fenced
// examples and malformed lines stay text; no transcript content is stripped here.
//
// `author` says whose text this is. Pass the transcript row (or `false`) for anything the
// operator did not write and no line becomes an attachment: the marker names a path on this
// machine, and honoring it from agent output would let the agent choose which local file the app
// previews. Left out, the text is taken to be the operator's, as every caller once assumed.
export function attachmentTextParts(text: string, author: AttachmentAuthor = true): AttachmentTextPart[] {
  // The same shape marker-free text gets below: one text part, whatever it holds.
  if (!(typeof author === "boolean" ? author : isOperatorRow(author))) return [{ text }];
  const parts: AttachmentTextPart[] = [];
  let prose: string[] = [];
  let fence = "";
  const flush = () => { if (prose.length) parts.push({ text: prose.join("\n") }); prose = []; };
  for (const line of text.split("\n")) {
    const marker = line.trimStart().match(/^(`{3,}|~{3,})/);
    if (marker) {
      if (!fence) fence = marker[1];
      else if (marker[1][0] === fence[0] && marker[1].length >= fence.length) fence = "";
      prose.push(line); continue;
    }
    if (!fence && line.startsWith("Attached file: ")) {
      const rest = line.slice("Attached file: ".length);
      // Some agents echo the composer's own JSON-quoted line back into their transcript with the
      // quotes stripped; fall back to the bare path so that round trip still renders a thumbnail.
      let path: unknown;
      try { path = JSON.parse(rest); } catch { path = rest; }
      if (typeof path === "string" && /^(\/|~\/|[A-Za-z]:[\\/]|\\\\)/.test(path) && !/[\r\n\0]/.test(path)) {
        flush(); parts.push({ attachment: attachmentFromPath(path) }); continue;
      }
    }
    prose.push(line);
  }
  flush();
  return parts;
}
