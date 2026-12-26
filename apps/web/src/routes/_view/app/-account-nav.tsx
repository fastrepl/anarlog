import {
  Code,
  PlugsConnected,
  ShareNetwork,
  User,
  type Icon,
} from "@anlg/ui/components/icons";
import { cn } from "@anlg/utils";

import { ACCOUNT_TABS, type AccountTabId } from "@/lib/account-tabs";

const TAB_ICONS: Record<AccountTabId, Icon> = {
  account: User,
  connections: PlugsConnected,
  notes: ShareNetwork,
  developer: Code,
};

export function AccountTabs({
  activeId,
  onSelect,
  onPreload,
}: {
  activeId: AccountTabId;
  onSelect: (tabId: AccountTabId) => void;
  onPreload?: (tabId: AccountTabId) => void;
}) {
  return (
    <nav aria-label="Account sections">
      <div role="tablist" className="flex gap-1 overflow-x-auto">
        {ACCOUNT_TABS.map((tab) => {
          const isActive = tab.id === activeId;
          const TabIcon = TAB_ICONS[tab.id];

          return (
            <button
              key={tab.id}
              type="button"
              role="tab"
              id={`account-tab-${tab.id}`}
              aria-selected={isActive}
              aria-controls={`account-tabpanel-${tab.id}`}
              onPointerEnter={() => onPreload?.(tab.id)}
              onFocus={() => onPreload?.(tab.id)}
              onClick={() => onSelect(tab.id)}
              className={cn([
                "flex h-9 shrink-0 cursor-pointer items-center gap-1.5 rounded-full px-3 text-sm font-medium whitespace-nowrap transition-colors",
                "focus-visible:outline-brand-dark focus-visible:outline-2 focus-visible:-outline-offset-2",
                isActive
                  ? "bg-surface-subtle text-fg"
                  : "text-brand-dark hover:bg-surface-subtle hover:text-fg",
              ])}
            >
              <TabIcon size={16} aria-hidden="true" />
              {tab.label}
            </button>
          );
        })}
      </div>
    </nav>
  );
}
