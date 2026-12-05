import { render, screen, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { afterEach, beforeEach, expect, test, vi } from "vitest"
import { App } from "../App"
import { stubFetchWithDemo } from "./fetch-demo"

const applyUpdate = vi.fn()

vi.mock("../lib/pwa", () => ({
  usePwa: () => ({ offline: true, updateReady: true }),
  pwa: () => ({ applyUpdate }),
}))

beforeEach(() => {
  stubFetchWithDemo()
  window.history.replaceState(null, "", "/")
})
afterEach(() => vi.unstubAllGlobals())

test("the shell shows when it is offline and offers a waiting update", async () => {
  const user = userEvent.setup()
  render(<App />)
  const sidebar = await screen.findByRole("complementary", { name: "Sidebar" })
  const status = within(sidebar).getByRole("status")
  expect(status).toHaveTextContent("Offline")
  expect(status).toHaveTextContent("Update ready")
  await user.click(within(status).getByRole("button", { name: "Reload" }))
  expect(applyUpdate).toHaveBeenCalledOnce()
})
