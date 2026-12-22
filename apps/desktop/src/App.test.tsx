import { clearMocks, mockIPC } from "@tauri-apps/api/mocks";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import App from "./App";
import { getAuthStatus, getDashboard } from "./lib/api";
import { dashboard } from "./dev/fixtures";

vi.mock("./lib/api", async (importOriginal) => ({
  ...await importOriginal<Record<string, unknown>>(),
  getDashboard: vi.fn(),
  getAuthStatus: vi.fn(),
}));
afterEach(() => { cleanup(); vi.unstubAllGlobals(); clearMocks(); vi.mocked(getDashboard).mockReset(); vi.mocked(getAuthStatus).mockReset(); });

describe("workspace loading and recovery", () => {
  it("keeps a labeled loading skeleton while the ledger is pending", () => {
    vi.mocked(getDashboard).mockReturnValue(new Promise(() => {}));
    render(<App />);
    expect(screen.getByLabelText("Loading ArcMeter")).toBeInTheDocument();
    expect(screen.queryByText("11.2M")).not.toBeInTheDocument();
  });
  it("explains an unavailable ledger and recovers on Retry", async () => {
    vi.mocked(getDashboard).mockRejectedValueOnce(new Error("Ledger temporarily unavailable")).mockResolvedValue(dashboard("today"));
    render(<App />);
    expect(await screen.findByRole("alert")).toHaveTextContent("Unable to load your ledger");
    expect(screen.getByRole("alert")).toHaveTextContent("Ledger temporarily unavailable");
    fireEvent.click(screen.getByRole("button", {name:"Retry"}));
    expect(await screen.findByRole("heading", {name:"Telemetry trend"})).toBeInTheDocument();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });
});

describe("paused cloud sync", () => {
  const signedOut = { configured: true, signedIn: false, approvalRequired: false, email: null, expiresAt: null };
  function openDesktopApp() {
    vi.stubGlobal("isTauri", true);
    mockIPC((command) => {
      if (command === "get_setting") return null;
      if (command.endsWith("_quota_status")) throw new Error("No quota in this test");
      return new Promise(() => {});
    }, { shouldMockEvents: true });
    vi.mocked(getDashboard).mockResolvedValue(dashboard("today"));
    render(<App />);
  }
  it("says that macOS needs permission and leads to the saved sign-in", async () => {
    vi.mocked(getAuthStatus).mockResolvedValue({ ...signedOut, approvalRequired: true });
    openDesktopApp();
    expect(await screen.findByText("Cloud sync is paused")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Review" }));
    expect(await screen.findByRole("button", { name: "Allow access" })).toBeInTheDocument();
    expect(screen.queryByText("Cloud sync is paused")).not.toBeInTheDocument();
  });
  it("stays quiet for someone who never signed in", async () => {
    vi.mocked(getAuthStatus).mockResolvedValue(signedOut);
    openDesktopApp();
    expect(await screen.findByRole("heading", { name: "Telemetry trend" })).toBeInTheDocument();
    expect(getAuthStatus).toHaveBeenCalled();
    expect(screen.queryByText("Cloud sync is paused")).not.toBeInTheDocument();
  });
});
