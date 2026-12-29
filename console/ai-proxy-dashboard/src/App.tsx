import { lazy, Suspense, useCallback, useEffect, useState } from "react"

import { fetchSession, login, logout } from "@/features/dashboard/api"
import { NavBar } from "@/features/dashboard/components/nav-bar"
import {
  DisabledView,
  LoadingView,
  LoginView,
  SessionErrorView,
} from "@/features/dashboard/components/session-shell"
import { useHashRoute } from "@/features/dashboard/hooks/use-hash-route"
import { useLayoutWidth } from "@/hooks/use-layout-width"
import type { ConsoleSession } from "@/features/dashboard/types"

// 按路由懒加载页面，避免登录页和轻量页面首屏下载 CodeMirror / Recharts 等重依赖
const DashboardPage = lazy(() => import("@/features/dashboard/components/dashboard-page").then((m) => ({ default: m.DashboardPage })))
const DetailPage = lazy(() => import("@/features/dashboard/components/detail-page").then((m) => ({ default: m.DetailPage })))
const ApiDocsPage = lazy(() => import("@/features/dashboard/components/api-docs-page").then((m) => ({ default: m.ApiDocsPage })))
const KeysPage = lazy(() => import("@/features/dashboard/components/keys-page").then((m) => ({ default: m.KeysPage })))
const LogsPage = lazy(() => import("@/features/dashboard/components/logs-page").then((m) => ({ default: m.LogsPage })))
const ProvidersPage = lazy(() => import("@/features/dashboard/components/providers-page").then((m) => ({ default: m.ProvidersPage })))
const ConcurrencyRulesPage = lazy(() => import("@/features/dashboard/components/concurrency-rules-page").then((m) => ({ default: m.ConcurrencyRulesPage })))
const ModelsPage = lazy(() => import("@/features/dashboard/components/models-page").then((m) => ({ default: m.ModelsPage })))
const RoutesPage = lazy(() => import("@/features/dashboard/components/routes-page").then((m) => ({ default: m.RoutesPage })))
const RustProxyPage = lazy(() => import("@/features/dashboard/components/rust-proxy-page").then((m) => ({ default: m.RustProxyPage })))
const SettingsPage = lazy(() => import("@/features/dashboard/components/settings-page").then((m) => ({ default: m.SettingsPage })))
const UsagePage = lazy(() => import("@/features/dashboard/components/usage-page").then((m) => ({ default: m.UsagePage })))

export function App() {
  const [session, setSession] = useState<ConsoleSession | null>(null)
  const [sessionError, setSessionError] = useState("")
  const [logoutPending, setLogoutPending] = useState(false)
  const [route, navigate] = useHashRoute()
  const [fullWidth] = useLayoutWidth()

  const loadSession = useCallback(async () => {
    try {
      const nextSession = await fetchSession()
      setSession(nextSession)
      setSessionError("")
    } catch (error) {
      setSessionError(error instanceof Error ? error.message : String(error))
    }
  }, [])

  useEffect(() => {
    void loadSession()
  }, [loadSession])

  const handleUnauthorized = useCallback(() => {
    setSession((current) => ({
      enabled: current?.enabled ?? true,
      authenticated: false,
    }))
  }, [])

  const handleLogin = useCallback(async (password: string, remember = true) => {
    await login(password, remember)
    setSession({ enabled: true, authenticated: true })
  }, [])

  const handleLogout = useCallback(async () => {
    try {
      setLogoutPending(true)
      await logout()
      setSession((current) => ({
        enabled: current?.enabled ?? true,
        authenticated: false,
      }))
    } finally {
      setLogoutPending(false)
    }
  }, [])

  if (sessionError) {
    return <SessionErrorView description={sessionError} />
  }

  if (session === null) {
    return <LoadingView />
  }

  if (!session.enabled) {
    return <DisabledView />
  }

  if (!session.authenticated) {
    return <LoginView onLogin={handleLogin} />
  }

  const activePage = route.page === "detail" ? "logs" : route.page === "models" ? "models" : route.page

  function renderPage() {
    switch (route.page) {
      case "monitor":
        return (
          <DashboardPage
            onUnauthorized={handleUnauthorized}
            onNavigateToLogs={() => navigate({ page: "logs" })}
          />
        )
      case "usage":
        return (
          <UsagePage
            onUnauthorized={handleUnauthorized}
            onNavigateToLogs={() => navigate({ page: "logs" })}
            initialClientFilter={route.client}
          />
        )
      case "providers":
        return (
          <ProvidersPage
            onUnauthorized={handleUnauthorized}
          />
        )
      case "concurrency-rules":
        return <ConcurrencyRulesPage onUnauthorized={handleUnauthorized} />
      case "models":
        return <ModelsPage onUnauthorized={handleUnauthorized} />
      case "routes":
        return (
          <RoutesPage
            activeTab={route.page === "routes" ? route.tab : undefined}
            onTabChange={(tab) => navigate({ page: "routes", tab })}
            onUnauthorized={handleUnauthorized}
          />
        )
      case "keys":
        return (
          <KeysPage
            onUnauthorized={handleUnauthorized}
            onViewUsage={(client) => navigate({ page: "usage", client })}
          />
        )
      case "settings":
        return (
          <SettingsPage
            onUnauthorized={handleUnauthorized}
          />
        )
      case "system":
        return (
          <RustProxyPage
            onUnauthorized={handleUnauthorized}
          />
        )
      case "detail":
        return (
          <DetailPage
            requestId={route.requestId}
            onUnauthorized={handleUnauthorized}
            onBack={() => navigate({ page: "logs" })}
          />
        )
      case "api":
        return <ApiDocsPage />
      case "logs":
      default:
        return <LogsPage onUnauthorized={handleUnauthorized} />

    }
  }

  return (
    <div className="flex h-screen flex-col overflow-hidden bg-card text-foreground">
      <NavBar
        activePage={activePage}
        onNavigate={(page) => navigate({ page })}
        logoutPending={logoutPending}
        onLogout={handleLogout}
      />
      <main className={`flex-1 ${activePage === "logs" ? "overflow-hidden" : "overflow-y-auto"}`}>
        <div
          className={`${fullWidth ? "" : "mx-auto max-w-[1540px]"} flex ${activePage === "logs" ? "h-full" : "min-h-[calc(100vh-4.25rem)]"} flex-col ${
            activePage === "monitor" ? "" : "px-3 py-3 sm:px-5 sm:py-5 lg:px-8 lg:py-7"
          }`}
        >
          <Suspense fallback={<div className="p-6 text-sm text-muted-foreground">加载中...</div>}>
            {renderPage()}
          </Suspense>
        </div>
      </main>
    </div>
  )
}

export default App
