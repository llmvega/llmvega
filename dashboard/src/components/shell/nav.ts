import { ActivityIcon, DatabaseIcon, MessageSquareTextIcon, SearchIcon, ServerIcon, BellIcon, BugIcon, FlaskConicalIcon, LayersIcon, LibraryIcon, TagIcon, SendToBackIcon, SettingsIcon, BoxesIcon, DatabaseZapIcon, FileCheck2Icon, HistoryIcon, RouteIcon, ScrollTextIcon, ShieldCheckIcon, Building2Icon, ChartColumnIcon, GaugeIcon, PiggyBankIcon, ContactIcon, FolderKanbanIcon, HomeIcon, KeyRoundIcon, LockKeyholeIcon, UserRoundIcon, UsersIcon, type LucideIcon } from "lucide-react";

export interface NavItem {
  href: string;
  label: string;
  icon: LucideIcon;
  /** Shown only to people who hold this permission somewhere. */
  permission?: string;
}

export interface NavSection {
  label?: string;
  items: NavItem[];
}

// Organised around admin jobs (ADR-013): Access, Models, Tools & data, Usage & Cost, Requests, Safety,
// Platform.
// Each screen is listed here.
export const NAV: NavSection[] = [
  { items: [{ href: "/", label: "Overview", icon: HomeIcon }] },
  {
    label: "Access",
    items: [
      { href: "/keys", label: "Keys", icon: KeyRoundIcon },
      { href: "/users", label: "Users", icon: UserRoundIcon, permission: "users:read" },
      { href: "/teams", label: "Teams", icon: UsersIcon, permission: "teams:read" },
      { href: "/projects", label: "Projects", icon: FolderKanbanIcon, permission: "projects:read" },
      { href: "/organizations", label: "Organizations", icon: Building2Icon, permission: "organizations:read" },
      { href: "/customers", label: "Customers", icon: ContactIcon, permission: "customers:read" },
    ],
  },
  {
    label: "Models",
    items: [
      { href: "/models", label: "Models", icon: BoxesIcon, permission: "models:read" },
      { href: "/credentials", label: "Credentials", icon: LockKeyholeIcon, permission: "models:read" },
      { href: "/model-hub", label: "Model hub", icon: LibraryIcon },
      { href: "/access-groups", label: "Access groups", icon: LayersIcon, permission: "access_groups:read" },
      { href: "/playground", label: "Playground", icon: FlaskConicalIcon },
      { href: "/debugger", label: "Request debugger", icon: BugIcon, permission: "models:read" },
    ],
  },
  {
    label: "Tools & data",
    items: [
      { href: "/mcp-servers", label: "MCP servers", icon: ServerIcon, permission: "mcp_servers:read" },
      { href: "/search-tools", label: "Search tools", icon: SearchIcon, permission: "search_tools:read" },
      { href: "/prompts", label: "Prompts", icon: MessageSquareTextIcon, permission: "prompts:read" },
      { href: "/vector-stores", label: "Vector stores", icon: DatabaseIcon, permission: "vector_stores:read" },
    ],
  },
  {
    label: "Usage & Cost",
    items: [
      { href: "/usage", label: "Usage", icon: ChartColumnIcon, permission: "usage:read" },
      { href: "/budgets", label: "Budgets", icon: PiggyBankIcon, permission: "budgets:read" },
      { href: "/tags", label: "Tags", icon: TagIcon, permission: "tags:read" },
      { href: "/rate-limits", label: "Rate limits", icon: GaugeIcon, permission: "rate_limits:read" },
    ],
  },
  {
    label: "Requests",
    items: [
      { href: "/logs", label: "Request log", icon: ScrollTextIcon, permission: "requests:read" },
      { href: "/log-destinations", label: "Log destinations", icon: SendToBackIcon, permission: "logs:read" },
      { href: "/audit", label: "Audit log", icon: HistoryIcon, permission: "audit:read" },
      { href: "/health", label: "Health", icon: ActivityIcon, permission: "models:read" },
    ],
  },
  {
    label: "Safety",
    items: [
      { href: "/guardrails", label: "Guardrails", icon: ShieldCheckIcon, permission: "guardrails:read" },
      { href: "/policies", label: "Policies", icon: FileCheck2Icon, permission: "guardrails:read" },
    ],
  },
  {
    label: "Platform",
    items: [
      { href: "/routing", label: "Routing", icon: RouteIcon, permission: "models:read" },
      { href: "/caching", label: "Caching", icon: DatabaseZapIcon, permission: "cache:read" },
      { href: "/alerts", label: "Alerts", icon: BellIcon, permission: "alerts:read" },
      { href: "/settings", label: "Settings", icon: SettingsIcon },
    ],
  },
];

export function isActive(pathname: string, href: string) {
  return href === "/" ? pathname === "/" : pathname === href || pathname.startsWith(`${href}/`);
}
