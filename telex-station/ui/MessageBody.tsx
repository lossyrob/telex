import { Component, memo, type ReactNode } from "react";
import Markdown from "react-markdown";
import remarkGfm from "remark-gfm";
import type { Root } from "hast";
import { visit } from "unist-util-visit";
import { jsonBody, jsonSummary, text } from "./model";

const elements = [
  "p",
  "h1",
  "h2",
  "h3",
  "h4",
  "h5",
  "h6",
  "ul",
  "ol",
  "li",
  "strong",
  "em",
  "del",
  "blockquote",
  "pre",
  "code",
  "br",
  "hr",
  "span",
  "sup",
  "table",
  "thead",
  "tbody",
  "tr",
  "th",
  "td",
];

// Transform the parsed tree before it reaches React. Destinations are text,
// never href/src attributes. Raw HTML is left to react-markdown's text renderer.
function inertMessage() {
  return (tree: Root) => {
    visit(tree, (node) => {
      if (node.type === "text") {
        node.value = text(node.value); // Includes controls decoded from Markdown entities.
      } else if (node.type === "element") {
        const { tagName, properties } = node;
        node.properties =
          tagName === "ol" && typeof properties.start === "number"
            ? { start: properties.start }
            : {};
        if (tagName === "a") {
          node.tagName = "span";
          const target = text(properties.href);
          const [label] = node.children;
          if (
            target &&
            !(
              node.children.length === 1 &&
              label?.type === "text" &&
              label.value === target
            )
          ) {
            node.children.push({ type: "text", value: ` (${target})` });
          }
        } else if (tagName === "img") {
          node.tagName = "span";
          node.children = [
            {
              type: "text",
              value: `Image: ${text(properties.alt) || "(no description)"} (${text(properties.src)})`,
            },
          ];
        } else if (tagName === "input") {
          node.tagName = "span";
          node.children = [
            { type: "text", value: properties.checked ? "[x]" : "[ ]" },
          ];
        }
      }
    });
  };
}

class FormatBoundary extends Component<
  { source: string; children: ReactNode },
  { failed: boolean }
> {
  state = { failed: false };
  static getDerivedStateFromError() {
    return { failed: true };
  }
  render() {
    return this.state.failed ? (
      <div className="msg-body">
        <small>Markdown could not be formatted. Showing original text.</small>
        <pre>{this.props.source}</pre>
      </div>
    ) : (
      this.props.children
    );
  }
}

export const MessageBody = memo(function MessageBody({
  body,
}: {
  body: string;
}) {
  const source = text(body);
  // Structured payloads (tool calls, result files) read better formatted than
  // as one long Markdown paragraph. Values stay inert text.
  const json = jsonBody(body);
  if (json !== null) {
    const pretty = text(JSON.stringify(json, null, 2));
    const long = pretty.split("\n").length > 40;
    return (
      <div className="msg-body json-body">
        <details open={!long}>
          <summary>
            {jsonSummary(json)}
            {long && (
              <span className="muted">
                {" "}
                · {pretty.split("\n").length} lines
              </span>
            )}
          </summary>
          <pre>
            <code>{pretty}</code>
          </pre>
        </details>
      </div>
    );
  }
  if (body.length > 128 * 1024) {
    return (
      <div className="msg-body">
        <small>Large message shown as plain text.</small>
        <pre>{source}</pre>
      </div>
    );
  }
  return (
    <FormatBoundary source={source}>
      <div className="msg-body markdown-body">
        <Markdown
          remarkPlugins={[remarkGfm]}
          rehypePlugins={[inertMessage]}
          allowedElements={elements}
          unwrapDisallowed
        >
          {source}
        </Markdown>
      </div>
    </FormatBoundary>
  );
});
