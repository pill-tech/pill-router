import { useCallback, useEffect, useState } from "react"
import { Toast, ToastClose, ToastDescription, ToastRegion, ToastTitle } from "@ui-sdk/react/toast"
import { get, onUnauthorized } from "./api/client"
import type { AuthStatus } from "./api/types"
import { Shell } from "./components/Shell"
import { Button } from "./components/ui"
import { connectWebMcp, portalAgent } from "./lib/agent"
import { useTheme } from "./lib/theme"
import { SignIn } from "./views/SignIn"

export function App() {
  const [theme, setTheme] = useTheme()
  const [auth, setAuth] = useState<AuthStatus | null>(null)
  const [authError, setAuthError] = useState(false)
  const [notice, setNotice] = useState<string | null>(null)

  const check = useCallback(() => {
    setAuthError(false)
    get<AuthStatus>("/api/auth/status").then(
      (s) => setAuth(s),
      () => setAuthError(true)
    )
  }, [])

  useEffect(() => {
    check()
    return onUnauthorized((why) => {
      // A bare 401 from a request still in flight must not wipe the reason already shown.
      if (why !== undefined) setNotice(why)
      setAuth((a) => ({ portal_auth: a?.portal_auth ?? "password", authenticated: false }))
    })
  }, [check])

  useEffect(() => connectWebMcp(portalAgent()), [])

  const signedOut = (why?: string) => {
    setNotice(why ?? null)
    setAuth({ portal_auth: "password", authenticated: false })
  }

  let body
  if (!auth) {
    // Nothing behind the gate mounts until the router says who may see it.
    body = authError ? (
      <main className="boot">
        <div className="err" role="alert">
          <span className="dot" />
          <span className="msg">Can't reach the router.</span>
          <Button className="btn btn-sm" onClick={check}>
            Retry
          </Button>
        </div>
      </main>
    ) : (
      <main className="boot" role="status" aria-label="Loading" />
    )
  } else if (auth.portal_auth === "password" && !auth.authenticated) {
    body = (
      <SignIn
        theme={theme}
        notice={notice}
        onSignedIn={() => {
          setNotice(null)
          setAuth({ portal_auth: "password", authenticated: true })
        }}
      />
    )
  } else {
    body = <Shell theme={theme} setTheme={setTheme} passwordMode={auth.portal_auth === "password"} onSignedOut={signedOut} />
  }

  return (
    <>
      {body}
      <ToastRegion side="bottom" align="end" data-agent-hidden>
        {() => (
          <Toast>
            <div className="toast-text">
              <ToastTitle />
              <ToastDescription />
            </div>
            <ToastClose className="btn btn-sm btn-ghost" aria-label="Dismiss">
              Dismiss
            </ToastClose>
          </Toast>
        )}
      </ToastRegion>
    </>
  )
}
