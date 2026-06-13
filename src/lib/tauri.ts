import { invoke } from '@tauri-apps/api/core';
import { Channel } from '@tauri-apps/api/core';
import type {
    BundleEntry,
    ComposerStatus,
    InstallProgress,
    MkcertStatus,
    NodeStatus,
    PhpConfig,
    PreferredTools,
    ProcessStatus,
    ProjectTemplate,
    Site,
    SiteLogsTail,
    SystemReport,
    ToolCatalog,
    ToolKind,
    ToolSlug,
} from '@/types';

export const tauri = {
    scanSystem: () => invoke<SystemReport>('scan_system'),
    setDnsPort: (port: number) => invoke<void>('set_dns_port', { port }),
    setupDnsResolver: (port?: number) => invoke<void>('setup_dns_resolver', { port }),
    startDnsmasq: (port?: number) => invoke<number>('start_dnsmasq', { port }),
    stopDnsmasq: () => invoke<void>('stop_dnsmasq'),
    startNginx: () => invoke<number>('start_nginx'),
    stopNginx: () => invoke<void>('stop_nginx'),
    reloadNginx: () => invoke<void>('reload_nginx'),
    startApache: () => invoke<number>('start_apache'),
    stopApache: () => invoke<void>('stop_apache'),
    reloadApache: () => invoke<void>('reload_apache'),
    startPhpFpm: () => invoke<number>('start_php_fpm'),
    stopPhpFpm: () => invoke<void>('stop_php_fpm'),
    servicesStatus: () => invoke<ProcessStatus[]>('services_status'),
    debugResetEnvironment: () => invoke<void>('debug_reset_environment'),
    openDevtools: () => invoke<void>('open_devtools'),
    listSites: () => invoke<Site[]>('list_sites'),
    addSite: (name: string, path: string, phpVersion?: string, webServer?: string, nodeCommand?: string) =>
        invoke<Site>('add_site', { req: { name, path, phpVersion, webServer, nodeCommand } }),
    removeSite: (id: number) => invoke<void>('remove_site', { id }),
    updateSitePhp: (id: number, phpVersion: string) =>
        invoke<Site>('update_site_php', { id, phpVersion }),
    updateSiteWebServer: (id: number, webServer: string) =>
        invoke<Site>('update_site_web_server', { id, webServer }),
    addSiteAlias: (id: number, domain: string) =>
        invoke<Site>('add_site_alias', { id, domain }),
    removeSiteAlias: (id: number, domain: string) =>
        invoke<Site>('remove_site_alias', { id, domain }),
    openSiteUrl: (id: number) => invoke<void>('open_site_url', { id }),
    revealSitePath: (id: number) => invoke<void>('reveal_site_path', { id }),
    openSiteInEditor: (id: number) => invoke<void>('open_site_in_editor', { id }),
    openSiteTerminal: (id: number) => invoke<void>('open_site_terminal', { id }),
    tailSiteLogs: (id: number) => invoke<SiteLogsTail>('tail_site_logs', { id }),
    listBundles: () => invoke<BundleEntry[]>('list_bundles'),
    installBundle: (
        engine: string,
        version: string | null,
        onProgress: (p: InstallProgress) => void,
    ) => {
        const channel = new Channel<InstallProgress>();
        channel.onmessage = onProgress;
        return invoke<BundleEntry>('install_bundle', {
            engine,
            version,
            onProgress: channel,
        });
    },
    uninstallBundle: (engine: string, version: string) =>
        invoke<void>('uninstall_bundle', { engine, version }),
    mkcertStatus: () => invoke<MkcertStatus>('mkcert_status'),
    installMkcertCa: () => invoke<void>('install_mkcert_ca'),
    updateSiteHttps: (id: number, enabled: boolean) =>
        invoke<Site>('update_site_https', { id, enabled }),
    composerStatus: () => invoke<ComposerStatus>('composer_status'),
    scaffoldAndAddSite: (
        template: ProjectTemplate,
        name: string,
        path: string,
        phpVersion?: string,
        webServer?: string,
        nodeCommand?: string,
    ) =>
        invoke<Site>('scaffold_and_add_site', {
            req: { template, name, path, phpVersion, webServer, nodeCommand },
        }),
    listToolCatalog: () => invoke<ToolCatalog>('list_tool_catalog'),
    getPreferredTools: () => invoke<PreferredTools>('get_preferred_tools'),
    setPreferredTool: (kind: ToolKind, slug: ToolSlug) =>
        invoke<void>('set_preferred_tool', { kind, slug }),
    phpConfig: () => invoke<PhpConfig>('php_config'),
    setPhpDirective: (line: string, key: string, value: string) =>
        invoke<void>('set_php_directive', { line, key, value }),
    resetPhpDirectives: (line: string) =>
        invoke<void>('reset_php_directives', { line }),
    nodeStatus: () => invoke<NodeStatus>('node_status'),
    startNodeSite: (id: number) => invoke<number>('start_node_site', { id }),
    stopNodeSite: (id: number) => invoke<void>('stop_node_site', { id }),
    nodeSiteStatus: (id: number) => invoke<ProcessStatus>('node_site_status', { id }),
};
