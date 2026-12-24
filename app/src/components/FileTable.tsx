import { useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { LoaderCircle, RefreshCw, SlidersHorizontal } from 'lucide-react';
import { useI18n } from '../i18n/useI18n';
import { cn } from '../lib/utils';
import { ALL_COLUMNS, FLEX_COLUMN_MIN_WIDTH, getColumnDef, type ColumnDef } from '../lib/columns';
import { useVirtualRows } from '../lib/useVirtualRows';
import { usePagedFiles } from '../lib/usePagedFiles';
import { FileRow, FILE_ROW_HEIGHT } from './FileRow';
import { Tooltip } from './Tooltip';
import { SearchInput } from './SearchInput';
import type { FileEntry, ColumnKey, Language } from '../types';

/** Width in px of the trailing column that holds the column settings button. */
const SETTINGS_COLUMN_WIDTH = 40;

/** Typing pause before the search is sent to the backend. */
const SEARCH_DEBOUNCE_MS = 150;
/** Loading status only appears for loads slower than this, so fast ones do not flash. */
const STATUS_DELAY_MS = 200;

interface FileTableProps {
  /** Scroll resets to the top when this changes (the active category). */
  categoryId: string;
  /** Bumped to refetch the visible rows (file changes, manual refresh). */
  reloadToken: number;
  columns: ColumnKey[];
  lang: Language;
  searchText: string;
  inFlight: boolean;
  refreshing: boolean;
  watchActive: boolean;
  onSearchChange: (text: string) => void;
  onClearSearch: () => void;
  onRefresh: () => void;
  /** Refetches the visible rows from the index (no rescan). */
  onReload: () => void;
  onToggleColumn: (key: string) => void;
  onContextMenu: (x: number, y: number, file: FileEntry) => void;
  searchInputRef?: React.RefObject<HTMLInputElement>;
}

interface FileStatusBarProps {
  count: number;
  busy: boolean;
  refreshing: boolean;
  watchActive: boolean;
}

function FileStatusBar({ count, busy, refreshing, watchActive }: FileStatusBarProps) {
  const { t } = useI18n();
  const [showLoadingStatus, setShowLoadingStatus] = useState(false);
  useEffect(() => {
    if (!busy) {
      setShowLoadingStatus(false);
      return;
    }
    const timer = setTimeout(() => setShowLoadingStatus(true), STATUS_DELAY_MS);
    return () => clearTimeout(timer);
  }, [busy]);

  return (
    <div className="flex items-center gap-2 px-3 py-1 border-t border-divider shrink-0 text-xs text-ink-secondary">
      <div className="flex items-center gap-2 min-w-0">
        {showLoadingStatus && (
          <span
            className="flex items-center gap-1.5 whitespace-nowrap"
            role="status"
            aria-live="polite"
          >
            <LoaderCircle className="animate-spin" size={12} aria-hidden="true" />
            <span>{t(refreshing ? 'loading.refreshing' : 'loading.files')}</span>
          </span>
        )}
        {(!showLoadingStatus || count > 0) && (
          <span
            className={cn(
              'whitespace-nowrap',
              showLoadingStatus && 'pl-2 border-l border-divider',
            )}
          >
            {t('files.count', { count })}
          </span>
        )}
      </div>
      <div className="flex-1" />
      {watchActive && (
        <Tooltip content={t('status.watching')} placement="top">
          <span className="flex items-center gap-1.5">
            <span className="w-1.5 h-1.5 rounded-full bg-green-500 animate-pulse" />
          </span>
        </Tooltip>
      )}
    </div>
  );
}

export function FileTable({
  categoryId,
  reloadToken,
  columns,
  lang,
  searchText,
  inFlight,
  refreshing,
  watchActive,
  onSearchChange,
  onClearSearch,
  onRefresh,
  onReload,
  onToggleColumn,
  onContextMenu,
  searchInputRef,
}: FileTableProps) {
  const { t } = useI18n();
  const [sortCol, setSortCol] = useState<ColumnKey>('createdAt');
  const [sortDir, setSortDir] = useState<'asc' | 'desc'>('asc');
  const [showColumnSettings, setShowColumnSettings] = useState(false);
  const columnSettingsRef = useRef<HTMLDivElement>(null);
  const scrollRef = useRef<HTMLDivElement>(null);

  // The input is bound to `searchText`; queries follow after a pause.
  const [debouncedSearch, setDebouncedSearch] = useState(searchText);
  useEffect(() => {
    const timer = setTimeout(() => setDebouncedSearch(searchText), SEARCH_DEBOUNCE_MS);
    return () => clearTimeout(timer);
  }, [searchText]);
  const query = debouncedSearch.trim();

  const columnDefs = useMemo(
    () => columns.map(getColumnDef).filter((d): d is ColumnDef => !!d),
    [columns],
  );
  const tableMinWidth = useMemo(
    () =>
      columnDefs.reduce((sum, d) => sum + (d.width ?? FLEX_COLUMN_MIN_WIDTH), 0) +
      SETTINGS_COLUMN_WIDTH,
    [columnDefs],
  );

  // The row count comes from the backend, which needs the visible range:
  // the range is computed from the last known count.
  const [count, setCount] = useState(0);
  const { start, end, paddingTop, paddingBottom } = useVirtualRows({
    count,
    rowHeight: FILE_ROW_HEIGHT,
    scrollRef,
  });

  const { total, rowAt, loading, fetching } = usePagedFiles({
    categoryId,
    search: query,
    sortCol,
    sortDesc: sortDir === 'desc',
    reloadToken,
    start,
    end,
    onRetry: onReload,
  });
  useEffect(() => setCount(total ?? 0), [total]);

  const busy = loading || fetching || refreshing;

  // A different category, query or ordering starts from the top. Reloads
  // keep the scroll position.
  useLayoutEffect(() => {
    if (scrollRef.current) scrollRef.current.scrollTop = 0;
  }, [categoryId, query, sortCol, sortDir]);

  const handleSort = (key: ColumnKey) => {
    if (sortCol === key) {
      setSortDir((d) => (d === 'asc' ? 'desc' : 'asc'));
    } else {
      setSortCol(key);
      setSortDir('asc');
    }
  };

  useEffect(() => {
    if (!showColumnSettings) return;
    const handleClickOutside = (e: MouseEvent) => {
      if (
        columnSettingsRef.current &&
        !columnSettingsRef.current.contains(e.target as Node)
      ) {
        setShowColumnSettings(false);
      }
    };
    const handleKeyDown = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setShowColumnSettings(false);
    };
    window.addEventListener('mousedown', handleClickOutside);
    window.addEventListener('keydown', handleKeyDown);
    return () => {
      window.removeEventListener('mousedown', handleClickOutside);
      window.removeEventListener('keydown', handleKeyDown);
    };
  }, [showColumnSettings]);

  return (
    <div className="flex flex-col flex-1 min-h-0">
      <div className="flex items-center gap-2 px-3 py-2 border-b border-divider shrink-0">
        <SearchInput
          value={searchText}
          onChange={onSearchChange}
          onClear={onClearSearch}
          placeholder={t('toolbar.searchFiles')}
          containerClassName="flex-1"
          inputRef={searchInputRef}
        />
        <button
          disabled={inFlight}
          aria-busy={inFlight}
          title={t('toolbar.refresh')}
          onClick={onRefresh}
          className="p-1.5 rounded hover:bg-hover-bg disabled:opacity-50 text-ink-secondary hover:text-ink transition"
        >
          <RefreshCw size={16} />
        </button>
      </div>

      <div ref={scrollRef} className="flex-1 overflow-auto relative">
        <table
          className="w-full table-fixed"
          style={{ minWidth: tableMinWidth }}
          aria-rowcount={count + 1}
          onContextMenu={(e) => e.preventDefault()}
        >
          <colgroup>
            {columnDefs.map((def) => (
              <col key={def.key} style={def.width ? { width: def.width } : undefined} />
            ))}
            <col style={{ width: SETTINGS_COLUMN_WIDTH }} />
          </colgroup>
          <thead className="sticky top-0 bg-surface-secondary z-10">
            <tr aria-rowindex={1} className="border-b border-divider">
              {columnDefs.map((def) => {
                const key = def.key;
                return (
                  <th
                    key={key}
                    onClick={() => def.sortable && handleSort(key)}
                    className={cn(
                      'px-3 py-2 text-xs font-medium text-ink-secondary text-left whitespace-nowrap overflow-hidden text-ellipsis',
                      def.align === 'right' && 'text-right',
                      def.align === 'center' && 'text-center',
                      def.sortable && 'cursor-pointer hover:text-ink',
                    )}
                  >
                    {t(def.labelKey)}
                    {sortCol === key && (
                      <span className="ml-1">{sortDir === 'asc' ? '▲' : '▼'}</span>
                    )}
                  </th>
                );
              })}
              <th className="relative px-2 py-2">
                <div ref={columnSettingsRef} className="relative">
                  <button
                    onClick={() => setShowColumnSettings((v) => !v)}
                    className="p-1 rounded hover:bg-hover-bg text-ink-secondary hover:text-ink"
                  >
                    <SlidersHorizontal size={14} />
                  </button>
                  {showColumnSettings && (
                    <div
                      className="absolute right-0 top-full mt-1 z-50 bg-surface-elevated border border-divider rounded-lg shadow-lg py-1 min-w-[160px]"
                      onClick={(e) => e.stopPropagation()}
                    >
                      {ALL_COLUMNS.map((col) => (
                        <label
                          key={col.key}
                          className="flex items-center gap-2 px-3 py-1.5 hover:bg-hover-bg cursor-pointer text-xs text-ink"
                        >
                          <input
                            type="checkbox"
                            checked={columns.includes(col.key)}
                            onChange={() => onToggleColumn(col.key)}
                          />
                          {t(col.labelKey)}
                        </label>
                      ))}
                    </div>
                  )}
                </div>
              </th>
            </tr>
          </thead>
          <tbody>
            {paddingTop > 0 && (
              <tr aria-hidden="true" style={{ height: paddingTop }}>
                <td colSpan={columnDefs.length + 1} className="p-0" />
              </tr>
            )}
            {Array.from({ length: end - start }, (_, i) => {
              const file = rowAt(start + i);
              return file ? (
                <FileRow
                  key={file.path}
                  file={file}
                  columns={columnDefs}
                  lang={lang}
                  rowIndex={start + i + 2}
                  onContextMenu={onContextMenu}
                />
              ) : (
                // Not fetched yet.
                <tr
                  key={`pending-${start + i}`}
                  aria-rowindex={start + i + 2}
                  style={{ height: FILE_ROW_HEIGHT }}
                >
                  <td colSpan={columnDefs.length + 1} className="p-0" />
                </tr>
              );
            })}
            {paddingBottom > 0 && (
              <tr aria-hidden="true" style={{ height: paddingBottom }}>
                <td colSpan={columnDefs.length + 1} className="p-0" />
              </tr>
            )}
          </tbody>
        </table>
        {total === 0 && (
          <div className="flex items-center justify-center py-12 text-ink-secondary text-sm">
            {t('files.noResults')}
          </div>
        )}

      </div>

      <FileStatusBar
        count={count}
        busy={busy}
        refreshing={refreshing}
        watchActive={watchActive}
      />
    </div>
  );
}
