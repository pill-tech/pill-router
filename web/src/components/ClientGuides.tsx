import { useMemo, useState } from "react"
import { Tabs, TabsList, TabsPanel, TabsTab } from "@ui-sdk/react/tabs"
import type { AuthSettings, ModelListEntry } from "../api/types"
import { CLIENT_ORDER, buildGuides, detectPlatform, liveOrigin, type ClientGuide, type ClientId, type McpTransport, type NotePart } from "../lib/clientGuides"
import { useResource } from "../lib/resource"
import { Link } from "../lib/router"
import { CopyButton, Seg, Skel } from "./ui"

type Gates = Pick<AuthSettings, "api" | "mcp">

/** Shown when the auth settings can't be read: a protected router must never get open snippets. */
export const PROTECTED_GATES: Gates = { api: "api_keys", mcp: "bearer_tokens" }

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
        <div className="guide-group" key={group.title}>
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
        </div>
      ))}
    </div>
  )
}

/**
 * `settings` undefined means they couldn't be read, so the snippets assume both gates are on.
 * `loading` shows a placeholder until they arrive.
 */
export function ClientGuides({ settings, loading = false }: { settings?: Gates; loading?: boolean }) {
  const [client, setClient] = useState<ClientId>("claude")
  const [transport, setTransport] = useState<McpTransport>("http")
  const models = useResource<{ models: ModelListEntry[] }>("/api/models")
  const { api, mcp } = settings ?? PROTECTED_GATES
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
        {loading ? null : <Seg label="MCP transport" size="sm" value={transport} onChange={setTransport} items={TRANSPORTS} />}
      </div>
      {loading ? (
        <div className="guides-loading" role="status" aria-label="Loading client guides">
          <Skel w="min(480px, 100%)" h={32} />
          <Skel w="100%" h={160} />
        </div>
      ) : (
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
      )}
    </section>
  )
}
