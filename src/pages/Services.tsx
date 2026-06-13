import { useEffect, useState } from 'react';
import { Download, Loader2, Play, RefreshCw, Square, Wand2 } from 'lucide-react';

import { ApacheInstallDialog } from '@/components/ApacheInstallDialog';
import { PageHeader } from '@/components/PageHeader';
import { Button } from '@/components/ui/button';
import { tauri } from '@/lib/tauri';
import type { BundleEntry, ProcessStatus, Site } from '@/types';

const STATE_DOT: Record<ProcessStatus['state'], string> = {
    running: 'bg-emerald-500',
    stopped: 'bg-muted-foreground/40',
    crashed: 'bg-destructive',
};

interface ManagedService {
    name: string;
    label: string;
    start: () => Promise<unknown>;
    stop: () => Promise<unknown>;
}

const SERVICES: ManagedService[] = [
    {
        name: 'dnsmasq',
        label: 'dnsmasq',
        start: () => tauri.startDnsmasq(),
        stop: () => tauri.stopDnsmasq(),
    },
    {
        name: 'nginx',
        label: 'Nginx',
        start: () => tauri.startNginx(),
        stop: () => tauri.stopNginx(),
    },
    {
        name: 'apache',
        label: 'Apache',
        start: () => tauri.startApache(),
        stop: () => tauri.stopApache(),
    },
    {
        name: 'php-fpm',
        label: 'PHP-FPM',
        start: () => tauri.startPhpFpm(),
        stop: () => tauri.stopPhpFpm(),
    },
];

interface ServicesProps {
    onOpenWizard: () => void;
}

function formatError(err: unknown, fallback: string): string {
    if (err instanceof Error) return err.message;
    if (typeof err === 'string' && err.length > 0) return err;
    return fallback;
}

export function Services({ onOpenWizard }: ServicesProps) {
    const [statuses, setStatuses] = useState<ProcessStatus[]>([]);
    const [busy, setBusy] = useState<string | null>(null);
    const [error, setError] = useState<string | null>(null);
    const [bundles, setBundles] = useState<BundleEntry[]>([]);
    const [apacheInstallOpen, setApacheInstallOpen] = useState(false);
    const [sites, setSites] = useState<Site[]>([]);

    const refreshBundles = async () => {
        try {
            setBundles(await tauri.listBundles());
        } catch {
            // Bundle catalog is best-effort UI hint; ignore.
        }
    };

    const refresh = async () => {
        try {
            const [svc, siteList] = await Promise.all([
                tauri.servicesStatus(),
                tauri.listSites(),
            ]);
            setStatuses(svc);
            setSites(siteList);
        } catch (err) {
            setError(formatError(err, 'Refresh failed.'));
        }
    };

    useEffect(() => {
        void refresh();
        void refreshBundles();
        const id = window.setInterval(() => {
            void refresh();
        }, 2000);
        return () => window.clearInterval(id);
    }, []);

    const stateOf = (name: string): ProcessStatus['state'] =>
        statuses.find((s) => s.name === name)?.state ?? 'stopped';
    const pidOf = (name: string): number | undefined =>
        statuses.find((s) => s.name === name)?.pid;
    const apacheInstalled = bundles.some(
        (b) => b.engine === 'apache' && b.installed,
    );
    const nodeSites = sites.filter((s) => s.webServer === 'node');
    const nodeInstalled = bundles.some(
        (b) => b.engine === 'node' && b.installed,
    );

    const run = async (svc: ManagedService, action: 'start' | 'stop') => {
        setBusy(svc.name);
        setError(null);
        try {
            if (action === 'start') await svc.start();
            else await svc.stop();
            await refresh();
        } catch (err) {
            setError(formatError(err, 'Operation failed.'));
        } finally {
            setBusy(null);
        }
    };

    const runNode = async (siteId: number, action: 'start' | 'stop') => {
        const key = `node:${siteId}`;
        setBusy(key);
        setError(null);
        try {
            if (action === 'start') await tauri.startNodeSite(siteId);
            else await tauri.stopNodeSite(siteId);
            await refresh();
        } catch (err) {
            setError(formatError(err, 'Operation failed.'));
        } finally {
            setBusy(null);
        }
    };

    return (
        <div>
            <div className="mb-6 flex items-start justify-between">
                <PageHeader
                    title="Services"
                    description="Engines Forge currently supervises."
                />
                <div className="flex items-center gap-2">
                    <Button variant="outline" size="sm" onClick={onOpenWizard}>
                        <Wand2 />
                        Open wizard
                    </Button>
                    <Button variant="outline" size="sm" onClick={refresh}>
                        <RefreshCw />
                        Refresh
                    </Button>
                </div>
            </div>

            {error && (
                <div className="mb-4 rounded-md border border-destructive/40 bg-destructive/10 px-3 py-2 text-sm">
                    {error}
                </div>
            )}

            <div className="overflow-hidden rounded-lg border border-border bg-card">
                <table className="w-full text-sm">
                    <thead className="bg-muted/50 text-xs uppercase tracking-wide text-muted-foreground">
                        <tr>
                            <th className="px-4 py-2 text-left font-medium">
                                Service
                            </th>
                            <th className="px-4 py-2 text-left font-medium">
                                State
                            </th>
                            <th className="px-4 py-2 text-left font-medium">
                                PID
                            </th>
                            <th className="px-4 py-2 text-right font-medium">
                                Actions
                            </th>
                        </tr>
                    </thead>
                    <tbody>
                        {SERVICES.map((svc) => {
                            const state = stateOf(svc.name);
                            const pid = pidOf(svc.name);
                            const isBusy = busy === svc.name;
                            return (
                                <tr
                                    key={svc.name}
                                    className="border-t border-border last:border-b-0"
                                >
                                    <td className="px-4 py-2.5 font-medium">
                                        {svc.label}
                                    </td>
                                    <td className="px-4 py-2.5">
                                        <span className="inline-flex items-center gap-2">
                                            <span
                                                className={`h-2 w-2 rounded-full ${STATE_DOT[state]}`}
                                            />
                                            {state}
                                        </span>
                                    </td>
                                    <td className="px-4 py-2.5 text-muted-foreground">
                                        {pid ?? '—'}
                                    </td>
                                    <td className="px-4 py-2.5 text-right">
                                        {svc.name === 'apache' && !apacheInstalled ? (
                                            <Button
                                                size="sm"
                                                variant="outline"
                                                onClick={() => setApacheInstallOpen(true)}
                                            >
                                                <Download />
                                                Install
                                            </Button>
                                        ) : state === 'running' ? (
                                            <Button
                                                size="sm"
                                                variant="ghost"
                                                onClick={() => run(svc, 'stop')}
                                                disabled={isBusy}
                                            >
                                                {isBusy ? (
                                                    <Loader2 className="animate-spin" />
                                                ) : (
                                                    <Square />
                                                )}
                                                Stop
                                            </Button>
                                        ) : (
                                            <Button
                                                size="sm"
                                                onClick={() =>
                                                    run(svc, 'start')
                                                }
                                                disabled={isBusy}
                                            >
                                                {isBusy ? (
                                                    <Loader2 className="animate-spin" />
                                                ) : (
                                                    <Play />
                                                )}
                                                Start
                                            </Button>
                                        )}
                                    </td>
                                </tr>
                            );
                        })}
                    </tbody>
                </table>
            </div>

            {nodeSites.length > 0 && (
                <div className="mt-6 overflow-hidden rounded-lg border border-border bg-card">
                    <div className="bg-muted/50 px-4 py-2 text-xs font-medium uppercase tracking-wide text-muted-foreground">
                        Node sites
                    </div>
                    <table className="w-full text-sm">
                        <thead className="bg-muted/50 text-xs uppercase tracking-wide text-muted-foreground">
                            <tr>
                                <th className="px-4 py-2 text-left font-medium">
                                    Site
                                </th>
                                <th className="px-4 py-2 text-left font-medium">
                                    State
                                </th>
                                <th className="px-4 py-2 text-left font-medium">
                                    PID
                                </th>
                                <th className="px-4 py-2 text-right font-medium">
                                    Actions
                                </th>
                            </tr>
                        </thead>
                        <tbody>
                            {nodeSites.map((site) => {
                                const svcName = `node-${site.name}`;
                                const status = statuses.find(
                                    (s) => s.name === svcName,
                                );
                                const state = status?.state ?? 'stopped';
                                const pid = status?.pid;
                                const nodeBusy =
                                    busy === `node:${site.id}`;
                                return (
                                    <tr
                                        key={site.id}
                                        className="border-t border-border last:border-b-0"
                                    >
                                        <td className="px-4 py-2.5 font-medium">
                                            {site.name}
                                        </td>
                                        <td className="px-4 py-2.5">
                                            <span className="inline-flex items-center gap-2">
                                                <span
                                                    className={`h-2 w-2 rounded-full ${STATE_DOT[state]}`}
                                                />
                                                {state}
                                            </span>
                                        </td>
                                        <td className="px-4 py-2.5 text-muted-foreground">
                                            {pid ?? '—'}
                                        </td>
                                        <td className="px-4 py-2.5 text-right">
                                            {!nodeInstalled ? (
                                                <span className="text-xs text-muted-foreground">
                                                    Node not installed
                                                </span>
                                            ) : state === 'running' ? (
                                                <Button
                                                    size="sm"
                                                    variant="ghost"
                                                    onClick={() =>
                                                        runNode(site.id, 'stop')
                                                    }
                                                    disabled={nodeBusy}
                                                >
                                                    {nodeBusy ? (
                                                        <Loader2 className="animate-spin" />
                                                    ) : (
                                                        <Square />
                                                    )}
                                                    Stop
                                                </Button>
                                            ) : (
                                                <Button
                                                    size="sm"
                                                    onClick={() =>
                                                        runNode(site.id, 'start')
                                                    }
                                                    disabled={nodeBusy}
                                                >
                                                    {nodeBusy ? (
                                                        <Loader2 className="animate-spin" />
                                                    ) : (
                                                        <Play />
                                                    )}
                                                    Start
                                                </Button>
                                            )}
                                        </td>
                                    </tr>
                                );
                            })}
                        </tbody>
                    </table>
                </div>
            )}

            <ApacheInstallDialog
                open={apacheInstallOpen}
                onClose={() => setApacheInstallOpen(false)}
                onInstalled={async () => {
                    setApacheInstallOpen(false);
                    await refreshBundles();
                    await refresh();
                }}
            />
        </div>
    );
}
