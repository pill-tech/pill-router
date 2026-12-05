import { useMemo, useState } from "react"
import { Tabs, TabsList, TabsPanel, TabsTab } from "@ui-sdk/react/tabs"
import type { AuthSettings, ModelListEntry } from "../api/types"
import { CLIENT_ORDER, buildGuides, detectPlatform, liveOrigin, type ClientGuide, type ClientId, type McpTransport, type NotePart } from "../lib/clientGuides"
import { useResource } from "../lib/resource"
import { Link } from "../lib/router"
import { CopyButton, Seg } from "./ui"

const TRANSPORTS: Array<{ value: McpTransport; label: string }> = [
  { value: "http", label: "Streamable HTTP" },
  { value: "stdio", label: "Local stdio" },
]

function Note({ parts }: { parts: NotePart[] }) {
  return (
    <p className="guide-note">
      {parts.map((part, i) =>
        typeof part === "string" ? (
          <span key={i}>{part}</span>
        ) : (
          <Link key={i} to={part.to}>
            {part.text}
          </Link>
        )
      )}
    </p>
  )
}

function Guide({ guide }: { guide: ClientGuide }) {
  return (
    <div className="guide">
      {guide.groups.map((group) => (
        <section className="guide-group" key={group.title} aria-label={`${guide.name} ${group.title}`}>
          <h3>{group.title}</h3>
          {group.snippets.map((s) => (
            <div className={s.where ? "guide-block" : "guide-block bare"} key={s.id} data-snippet={s.id}>
              <div className="guide-block-h">
                {s.where ? (
                  <span className="guide-where" translate="no">
                    {s.where}
                  </span>
                ) : null}
                <CopyButton text={s.code} what={s.label} />
              </div>
              <pre className="snippet" translate="no">
                {s.code}
              </pre>
            </div>
          ))}
          {group.note ? <Note parts={group.note} /> : null}
        </section>
      ))}
    </div>
  )
}

export function ClientGuides({ settings }: { settings?: Pick<AuthSettings, "api" | "mcp"> }) {
  const [client, setClient] = useState<ClientId>("claude")
  const [transport, setTransport] = useState<McpTransport>("http")
  const models = useResource<{ models: ModelListEntry[] }>("/api/models")
  const api = settings?.api ?? "none"
  const mcp = settings?.mcp ?? "none"
  const routes = models.data?.models
  const guides = useMemo(
    () =>
      buildGuides({
        origin: liveOrigin(),
        api,
        mcp,
        transport,
        routes,
        platform: typeof navigator === "undefined" ? "mac" : detectPlatform(navigator.userAgent),
      }),
    [api, mcp, transport, routes]
  )

  return (
    <section className="sec" aria-labelledby="connect-h">
      <div className="sec-h">
        <h2 id="connect-h">Connect a client</h2>
        <Seg label="MCP transport" size="sm" value={transport} onChange={setTransport} items={TRANSPORTS} />
      </div>
      <Tabs className="guides" value={client} onValueChange={(v) => v && setClient(v as ClientId)}>
        <TabsList className="guide-tabs" aria-label="Client">
          {CLIENT_ORDER.map((c) => (
            <TabsTab key={c.id} value={c.id}>
              {c.name}
            </TabsTab>
          ))}
        </TabsList>
        {guides.map((g) => (
          <TabsPanel key={g.id} value={g.id}>
            <Guide guide={g} />
          </TabsPanel>
        ))}
      </Tabs>
    </section>
  )
}
