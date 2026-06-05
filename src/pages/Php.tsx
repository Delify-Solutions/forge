import { useCallback, useEffect, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Loader2, RefreshCw, RotateCcw } from 'lucide-react';

import { PageHeader } from '@/components/PageHeader';
import { Button } from '@/components/ui/button';
import { tauri } from '@/lib/tauri';
import type { PhpConfig, PhpDirective, PhpLineConfig } from '@/types';

// ---------------------------------------------------------------------------
// Directive groups — used only for UI sectioning.
// ---------------------------------------------------------------------------

type DirectiveGroup = 'Limits' | 'Errors' | 'Opcache';

function directiveGroup(key: string): DirectiveGroup {
    switch (key) {
        case 'memory_limit':
        case 'upload_max_filesize':
        case 'post_max_size':
        case 'max_execution_time':
            return 'Limits';
        case 'display_errors':
        case 'error_reporting':
        case 'date.timezone':
            return 'Errors';
        default:
            return 'Opcache';
    }
}

// ---------------------------------------------------------------------------
// Error shape helpers (per Services.tsx 0.0.5 fix — Tauri rejects with a
// raw string, not an Error instance).
// ---------------------------------------------------------------------------

function formatError(err: unknown, fallback: string): string {
    if (err instanceof Error) return err.message;
    if (typeof err === 'string' && err.length > 0) return err;
    return fallback;
}

// ---------------------------------------------------------------------------
// Directive row component
// ---------------------------------------------------------------------------

interface DirectiveRowProps {
    directive: PhpDirective;
    line: string;
    disabled: boolean;
    onApply: (line: string, key: string, value: string) => Promise<void>;
}

function DirectiveRow({ directive, line, disabled, onApply }: DirectiveRowProps) {
    const { t } = useTranslation();
    const [draft, setDraft] = useState(directive.value);
    const [busy, setBusy] = useState(false);
    const [error, setError] = useState<string | null>(null);

    // Sync draft when parent refreshes the value.
    useEffect(() => {
        setDraft(directive.value);
    }, [directive.value]);

    const isDirty = draft !== directive.value;

    const handleApply = async () => {
        setBusy(true);
        setError(null);
        try {
            await onApply(line, directive.key, draft);
        } catch (err) {
            setError(formatError(err, t('php.applyFailed')));
        } finally {
            setBusy(false);
        }
    };

    const label =
        t(`php.directives.${directive.key}`, { defaultValue: directive.key });

    return (
        <div className="grid grid-cols-[1fr_auto] items-start gap-3 py-2.5 border-t border-border first:border-t-0">
            <div>
                <div className="flex items-center gap-2">
                    <span className="text-sm font-medium">{label}</span>
                    {directive.renderClass === 'adminValue' && (
                        <span className="rounded bg-muted px-1 py-0.5 text-xs text-muted-foreground">
                            admin
                        </span>
                    )}
                </div>
                <p className="mt-0.5 text-xs text-muted-foreground">
                    {t('php.directiveDefault', { value: directive.default })}
                </p>
                {error && (
                    <p className="mt-1 text-xs text-destructive">{error}</p>
                )}
            </div>
            <div className="flex items-center gap-2">
                <input
                    type="text"
                    value={draft}
                    onChange={(e) => setDraft(e.target.value)}
                    disabled={disabled || busy}
                    className="h-8 w-40 rounded-md border border-input bg-background px-2 text-sm disabled:opacity-50"
                    onKeyDown={(e) => {
                        if (e.key === 'Enter' && isDirty) void handleApply();
                    }}
                />
                <Button
                    size="sm"
                    variant={isDirty ? 'default' : 'outline'}
                    disabled={disabled || busy || !isDirty}
                    onClick={() => void handleApply()}
                    className="min-w-[72px]"
                >
                    {busy ? (
                        <Loader2 className="h-3 w-3 animate-spin" />
                    ) : null}
                    {t('php.apply')}
                </Button>
            </div>
        </div>
    );
}

// ---------------------------------------------------------------------------
// Per-line card
// ---------------------------------------------------------------------------

interface LineCardProps {
    lineConfig: PhpLineConfig;
    restarting: boolean;
    onApplyDirective: (line: string, key: string, value: string) => Promise<void>;
    onReset: (line: string) => Promise<void>;
}

function LineCard({ lineConfig, restarting, onApplyDirective, onReset }: LineCardProps) {
    const { t } = useTranslation();
    const [resetBusy, setResetBusy] = useState(false);
    const [resetError, setResetError] = useState<string | null>(null);

    const groups: DirectiveGroup[] = ['Limits', 'Errors', 'Opcache'];
    const groupKey: Record<DirectiveGroup, string> = {
        Limits: 'php.groupLimits',
        Errors: 'php.groupErrors',
        Opcache: 'php.groupOpcache',
    };

    const handleReset = async () => {
        setResetBusy(true);
        setResetError(null);
        try {
            await onReset(lineConfig.line);
        } catch (err) {
            setResetError(formatError(err, t('php.resetFailed')));
        } finally {
            setResetBusy(false);
        }
    };

    return (
        <section className="overflow-hidden rounded-lg border border-border bg-card">
            {/* Card header */}
            <div className="flex items-center justify-between border-b border-border bg-muted/50 px-4 py-3">
                <div className="flex items-center gap-3">
                    <h2 className="text-sm font-semibold">PHP {lineConfig.line}</h2>
                    {restarting && (
                        <span className="inline-flex items-center gap-1 text-xs text-muted-foreground">
                            <Loader2 className="h-3 w-3 animate-spin" />
                            {t('php.restarting')}
                        </span>
                    )}
                </div>
                <Button
                    size="sm"
                    variant="ghost"
                    onClick={() => void handleReset()}
                    disabled={restarting || resetBusy}
                >
                    {resetBusy ? (
                        <Loader2 className="h-3 w-3 animate-spin" />
                    ) : (
                        <RotateCcw className="h-3 w-3" />
                    )}
                    {t('php.reset')}
                </Button>
            </div>

            {resetError && (
                <div className="border-b border-destructive/30 bg-destructive/10 px-4 py-2 text-xs text-destructive">
                    {resetError}
                </div>
            )}

            {/* Extensions */}
            <div className="border-b border-border px-4 py-4">
                <h3 className="mb-2 text-xs font-semibold uppercase tracking-wide text-muted-foreground">
                    {t('php.extensionsTitle')}
                </h3>
                <p className="mb-3 text-xs text-muted-foreground">
                    {t('php.extensionsNote')}
                </p>
                <div className="flex flex-wrap gap-1.5">
                    {lineConfig.extensions.length === 0 ? (
                        <span className="text-xs text-muted-foreground">—</span>
                    ) : (
                        lineConfig.extensions.map((ext) => (
                            <span
                                key={ext}
                                className="rounded bg-muted px-2 py-0.5 text-xs text-foreground"
                            >
                                {ext}
                            </span>
                        ))
                    )}
                </div>
            </div>

            {/* Directives by group */}
            <div className="px-4 py-4">
                <h3 className="mb-3 text-xs font-semibold uppercase tracking-wide text-muted-foreground">
                    {t('php.directivesTitle')}
                </h3>
                <div className="space-y-4">
                    {groups.map((group) => {
                        const groupDirectives = lineConfig.directives.filter(
                            (d) => directiveGroup(d.key) === group,
                        );
                        if (groupDirectives.length === 0) return null;
                        return (
                            <div key={group}>
                                <p className="mb-1 text-xs font-medium text-muted-foreground">
                                    {t(groupKey[group])}
                                </p>
                                <div>
                                    {groupDirectives.map((d: PhpDirective) => (
                                        <DirectiveRow
                                            key={d.key}
                                            directive={d}
                                            line={lineConfig.line}
                                            disabled={restarting}
                                            onApply={onApplyDirective}
                                        />
                                    ))}
                                </div>
                            </div>
                        );
                    })}
                </div>
            </div>
        </section>
    );
}

// ---------------------------------------------------------------------------
// Main page
// ---------------------------------------------------------------------------

export function Php() {
    const { t } = useTranslation();
    const [config, setConfig] = useState<PhpConfig | null>(null);
    const [loading, setLoading] = useState(true);
    const [loadError, setLoadError] = useState<string | null>(null);
    // Track which lines are currently triggering an FPM restart.
    const [restarting, setRestarting] = useState<Set<string>>(new Set());

    const load = useCallback(async () => {
        setLoading(true);
        setLoadError(null);
        try {
            const cfg = await tauri.phpConfig();
            setConfig(cfg);
        } catch (err) {
            setLoadError(formatError(err, 'Failed to load PHP configuration.'));
        } finally {
            setLoading(false);
        }
    }, []);

    useEffect(() => {
        void load();
    }, [load]);

    const handleApplyDirective = async (
        line: string,
        key: string,
        value: string,
    ) => {
        setRestarting((prev) => new Set(prev).add(line));
        try {
            await tauri.setPhpDirective(line, key, value);
            const cfg = await tauri.phpConfig();
            setConfig(cfg);
        } finally {
            setRestarting((prev) => {
                const next = new Set(prev);
                next.delete(line);
                return next;
            });
        }
    };

    const handleReset = async (line: string) => {
        setRestarting((prev) => new Set(prev).add(line));
        try {
            await tauri.resetPhpDirectives(line);
            const cfg = await tauri.phpConfig();
            setConfig(cfg);
        } finally {
            setRestarting((prev) => {
                const next = new Set(prev);
                next.delete(line);
                return next;
            });
        }
    };

    return (
        <div>
            <div className="mb-6 flex items-start justify-between">
                <PageHeader
                    title={t('php.title')}
                    description={t('php.subtitle')}
                />
                <Button variant="outline" size="sm" onClick={() => void load()}>
                    <RefreshCw />
                    {t('common.rescan')}
                </Button>
            </div>

            {loading && (
                <div className="flex items-center gap-2 text-sm text-muted-foreground">
                    <Loader2 className="h-4 w-4 animate-spin" />
                    {t('common.loading')}
                </div>
            )}

            {!loading && loadError && (
                <div className="rounded-lg border border-destructive bg-destructive/10 p-4 text-sm text-destructive">
                    <p>{loadError}</p>
                    <button
                        onClick={() => void load()}
                        className="mt-2 underline underline-offset-2"
                    >
                        {t('common.rescan')}
                    </button>
                </div>
            )}

            {!loading && !loadError && config && config.lines.length === 0 && (
                <div className="rounded-lg border border-border bg-card p-8 text-center">
                    <p className="font-medium">{t('php.emptyTitle')}</p>
                    <p className="mt-1 text-sm text-muted-foreground">
                        {t('php.emptySubtitle')}
                    </p>
                </div>
            )}

            {!loading && !loadError && config && config.lines.length > 0 && (
                <div className="space-y-6">
                    {config.lines.map((lineConfig) => (
                        <LineCard
                            key={lineConfig.line}
                            lineConfig={lineConfig}
                            restarting={restarting.has(lineConfig.line)}
                            onApplyDirective={handleApplyDirective}
                            onReset={handleReset}
                        />
                    ))}
                </div>
            )}
        </div>
    );
}
