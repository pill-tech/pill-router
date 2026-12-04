import { useState } from "react"
import { Button } from "@ui-sdk/react/button"
import { Field, FieldError, FieldLabel } from "@ui-sdk/react/field"
import { PasswordInput, PasswordInputControl, PasswordInputToggle } from "@ui-sdk/react/password-input"
import { errorMessage, post } from "../api/client"
import { Brand } from "../components/Brand"
import type { Theme } from "../lib/theme"

export function SignIn({ theme, notice, onSignedIn }: { theme: Theme; notice?: string | null; onSignedIn: () => void }) {
  const [password, setPassword] = useState("")
  const [error, setError] = useState<string | null>(null)

  async function submit() {
    setError(null)
    try {
      await post("/api/auth/login", { password })
      onSignedIn()
    } catch (e) {
      setError(errorMessage(e) === "wrong password" ? "Wrong password" : errorMessage(e))
    }
  }

  return (
    <main className="signin">
      <div className="signin-card">
        <Brand theme={theme} />
        <h1>Sign in</h1>
        {notice ? (
          <p className="signin-note" role="status">
            {notice}
          </p>
        ) : null}
        <form
          className="form"
          onSubmit={(e) => {
            e.preventDefault()
          }}
        >
          <Field invalid={error !== null}>
            <FieldLabel>Password</FieldLabel>
            <PasswordInput value={password} onValueChange={(v) => setPassword(v)} required autoComplete="current-password">
              <PasswordInputControl autoFocus />
              <PasswordInputToggle aria-label="Show password">Show</PasswordInputToggle>
            </PasswordInput>
            <FieldError match={error !== null}>{error}</FieldError>
          </Field>
          <div>
            <Button type="submit" className="btn btn-inv btn-lg" disabled={!password} onClick={submit}>
              Sign in
            </Button>
          </div>
        </form>
      </div>
    </main>
  )
}
