import { StrictMode } from "react"
import { createRoot } from "react-dom/client"
import { App } from "./App"
import { startPwa } from "./lib/pwa"
import "./styles/app.css"

startPwa(import.meta.env.PROD)

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <App />
  </StrictMode>
)
