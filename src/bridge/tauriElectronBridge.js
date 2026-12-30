import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { getCurrentWindow } from '@tauri-apps/api/window';

function subscribeEvent(eventName, cb) {
  if (typeof cb !== 'function') return () => {};
  let disposed = false;
  let unlisten = null;
  listen(eventName, (event) => {
    if (!disposed) cb(event.payload);
  }).then((fn) => {
    if (disposed) fn();
    else unlisten = fn;
  }).catch(() => {});
  return () => {
    disposed = true;
    try { unlisten?.(); } catch {}
  };
}

function safeInvoke(cmd, args = {}) {
  return invoke(cmd, args);
}

export function createTauriElectronBridge() {
  const currentWindow = () => getCurrentWindow();

  return {
    platform: 'win32',

    // 窗口控制（无边框窗口融入）
    windowMinimize: () => currentWindow().minimize().catch(() => {}),
    windowToggleMaximize: () => currentWindow().toggleMaximize().catch(() => {}),
    windowClose: () => currentWindow().close().catch(() => {}),

    // 公共详情、评论与弹幕
    getPublicDetails: (seriesId, vid = '') => safeInvoke('get_public_details', { seriesId, vid }),
    getEpisodeComments: (options = {}) => safeInvoke('get_episode_comments', { options }),
    getEpisodeDanmaku: (options = {}) => safeInvoke('get_episode_danmaku', { options }),

    // 文本/弹幕导出事件
    onTextExportDone: cb => subscribeEvent('text-export-done', cb),
    onTextExportProgress: cb => subscribeEvent('text-export-progress', cb),

    // 小窗隐身 / 透明度 / 鼠标穿透 / 防休眠 / 竖屏适配 / 老板键 / 托盘
    setStealthMode: enabled => safeInvoke('set_stealth_mode', { enabled: Boolean(enabled) }),
    getWindowOpacity: () => safeInvoke('get_window_opacity'),
    setWindowOpacity: value => safeInvoke('set_window_opacity', { value }),
    onWindowOpacityChanged: cb => subscribeEvent('window-opacity-changed', cb),
    getMousePassthrough: () => safeInvoke('get_mouse_passthrough'),
    setMousePassthrough: enabled => safeInvoke('set_mouse_passthrough', { enabled: Boolean(enabled) }),
    toggleMousePassthrough: () => safeInvoke('toggle_mouse_passthrough'),
    setMousePassthroughKey: key => safeInvoke('set_mouse_passthrough_key', { key }),
    onMousePassthroughState: cb => subscribeEvent('mouse-passthrough-state', cb),
    setKeepAwake: enabled => safeInvoke('set_keep_awake', { enabled: Boolean(enabled) }),
    getPortraitFit: () => safeInvoke('get_portrait_fit'),
    fitPortraitWindow: payload => safeInvoke('fit_portrait_window', { payload }),
    onPortraitFitState: cb => subscribeEvent('portrait-fit-state', cb),
    onWindowLayoutChanged: cb => subscribeEvent('window-layout-changed', cb),
    saveVideoScreenshot: payload => safeInvoke('save_video_screenshot', { payload }),
    hideToTray: () => safeInvoke('hide_to_tray'),
    setFloatingPlayerAspectRatio: (width, height) => safeInvoke('set_floating_player_aspect_ratio', { width, height }).catch(() => {}),
    getBossKeyState: () => safeInvoke('get_boss_key_state'),
    setBossKey: value => safeInvoke('set_boss_key', { value }),
    onBossKeyState: cb => subscribeEvent('boss-key-state', cb),
    onStealthState: cb => subscribeEvent('stealth-state', cb),

    // 公告与取源策略包（Ed25519 验签）
    checkAnnouncements: (options = {}) => safeInvoke('check_announcements', { options }),
    getCurrentAnnouncement: () => safeInvoke('get_current_announcement'),
    acknowledgeAnnouncement: payload => safeInvoke('acknowledge_announcement', { payload }),
    dismissAnnouncement: payload => safeInvoke('dismiss_announcement', { payload }),
    getAnnouncementPreferences: () => safeInvoke('get_announcement_preferences'),
    setAnnouncementPreferences: patch => safeInvoke('set_announcement_preferences', { patch }),
    onAnnouncementPreferences: cb => subscribeEvent('announcement-preferences-changed', cb),
    getSourcePackStatus: () => safeInvoke('get_source_pack_status'),
    setSourcePackEnabled: enabled => safeInvoke('set_source_pack_enabled', { enabled: Boolean(enabled) }),
    checkSourcePack: () => safeInvoke('check_source_pack'),
    rollbackSourcePack: () => safeInvoke('rollback_source_pack'),
    getPlaybackSourceOrder: () => safeInvoke('get_playback_source_order'),
    setPlaybackSourceOrder: order => safeInvoke('set_playback_source_order', { order }),
    testPlaybackSource: sourceId => safeInvoke('test_playback_source', { sourceId }),
    onSourcePackStatus: cb => subscribeEvent('source-pack-status', cb),

    // 应用自更新（GitHub Releases 一键检查与重启更新）
    checkAppUpdate: () => safeInvoke('check_app_update'),
    openAppUpdate: () => safeInvoke('open_app_update'),
    openDownloadPage: () => safeInvoke('open_download_page'),
    getAppUpdateState: () => safeInvoke('get_app_update_state'),
    downloadAppUpdate: () => safeInvoke('download_app_update'),
    cancelAppUpdate: () => safeInvoke('cancel_app_update'),
    installAppUpdate: () => safeInvoke('install_app_update'),
    onAppUpdateState: cb => subscribeEvent('app-update-state', cb),
    onAppUpdatePreference: cb => subscribeEvent('app-update-preference', cb),
    getAppInfo: () => safeInvoke('get_app_info'),
    getPlaybackGpuState: () => safeInvoke('get_playback_gpu_state'),
    onPlaybackGpuState: cb => subscribeEvent('playback-gpu-state', cb),
    setInterfaceLanguage: language => safeInvoke('set_interface_language', { language }),
    openExternalUrl: url => safeInvoke('open_external_url', { url }),

    // 解析与下载
    hongguoResolve: input => safeInvoke('hongguo_resolve', { input }),
    hongguoDownloadBatch: payload => safeInvoke('hongguo_download_batch', { payload }),
    pauseTextExport: requestId => safeInvoke('pause_text_export', { requestId }),
    resumeTextExport: requestId => safeInvoke('resume_text_export', { requestId }),
    cancelTextExport: requestId => safeInvoke('cancel_text_export', { requestId }),

    // 搜索与剧库
    searchSuggest: keyword => safeInvoke('search_suggest', { keyword }),
    resolveShareLink: text => safeInvoke('resolve_share_link', { text }),
    generateShareLink: payload => safeInvoke('generate_share_link', { payload }),
    dislikeSeries: (seriesId, disliked) => safeInvoke('dislike_series', { seriesId, disliked: Boolean(disliked) }),
    saveTastePreferences: payload => safeInvoke('save_taste_preferences', { payload }),
    searchSeries: (keyword, options = {}) => safeInvoke('search_series', { keyword, options }),
    searchSeriesMore: (keyword, options = {}) => safeInvoke('search_series_more', { keyword, options }),
    findSeriesSequels: (seriesId, options = {}) => safeInvoke('find_series_sequels', { seriesId, options }),
    searchResolve: (seriesId, options = {}) => safeInvoke('search_resolve', { seriesId, options }),
    searchWindowShow: async () => ({ success: true }),
    getSeriesList: (options = {}) => safeInvoke('get_series_list', { options }),
    forgetSeries: (seriesId, options = {}) => safeInvoke('forget_series', { seriesId, options }),
    forgetAllSeries: (options = {}) => safeInvoke('forget_all_series', { options }),
    removeWatchHistory: seriesId => safeInvoke('remove_watch_history', { seriesId }),
    cleanupWatchedEpisode: (seriesId, vidIndex) => safeInvoke('cleanup_watched_episode', { seriesId, vidIndex }),
    removeSeries: seriesId => safeInvoke('remove_series', { seriesId }),
    purgeEmptySeries: () => safeInvoke('purge_empty_series'),
    restoreDismissedSeries: () => safeInvoke('restore_dismissed_series'),
    dismissedCount: () => safeInvoke('dismissed_count'),
    rescanDownloads: () => safeInvoke('rescan_downloads'),

    // 在线播放与本地代理缓存
    prepareOnlinePlay: payload => safeInvoke('prepare_online_play', { payload }),
    promoteOnlinePlay: payload => safeInvoke('promote_online_play', { payload }),
    releaseOnlinePlay: payload => safeInvoke('release_online_play', { payload }),
    onlineCacheStatus: () => safeInvoke('online_cache_status'),
    clearSeriesPlaybackCache: seriesId => safeInvoke('clear_series_playback_cache', { seriesId }),
    clearOnlineCache: () => safeInvoke('clear_online_cache'),
    onOnlinePlayProgress: cb => subscribeEvent('online-play-progress', cb),

    // 兼容转码与缓存状态
    transcodeForPlayback: payload => safeInvoke('transcode_for_playback', { payload }),
    promoteTranscodeForPlayback: payload => safeInvoke('promote_transcode_for_playback', { payload }),
    prepareGroupMovie: payload => safeInvoke('prepare_group_movie', { payload }),
    releaseGroupMovie: id => safeInvoke('release_group_movie', { id }),
    checkCompatCache: payload => safeInvoke('check_compat_cache', { payload }),
    cancelTranscodeForPlayback: payload => safeInvoke('cancel_transcode_for_playback', { payload }),
    compatCacheStatus: () => safeInvoke('compat_cache_status'),
    clearCompatCache: () => safeInvoke('clear_compat_cache'),
    appCacheStatus: () => safeInvoke('app_cache_status'),
    clearAppCache: (target = 'all') => safeInvoke('clear_app_cache', { target }),
    decodeCapability: () => safeInvoke('decode_capability'),
    onTranscodeProgress: cb => subscribeEvent('transcode-progress', cb),

    // 自定义来源与内置来源（保留红果/西饭/河马）
    getCustomSources: () => safeInvoke('get_custom_sources'),
    saveCustomSource: draft => safeInvoke('save_custom_source', { draft }),
    deleteCustomSource: id => safeInvoke('delete_custom_source', { id }),
    testCustomSource: draft => safeInvoke('test_custom_source', { draft }),
    pickCustomSourcesImportFile: () => safeInvoke('pick_custom_sources_import_file'),
    previewCustomSourcesImport: text => safeInvoke('preview_custom_sources_import', { text }),
    fetchCustomSourcesImportUrl: url => safeInvoke('fetch_custom_sources_import_url', { url }),
    importCustomSources: payload => safeInvoke('import_custom_sources', { payload }),
    exportCustomSources: () => safeInvoke('export_custom_sources'),
    getMediaSources: () => safeInvoke('get_media_sources'),
    setBuiltinSourceEnabled: (id, enabled) => safeInvoke('set_builtin_source_enabled', { id, enabled: Boolean(enabled) }),
    onMediaSourcesChanged: cb => subscribeEvent('media-sources-changed', cb),
    browseCategories: () => safeInvoke('browse_categories'),
    browseList: (options = {}) => safeInvoke('browse_list', { options }),
    getNewDramaRecommendations: (options = {}) => safeInvoke('new_dramas_recommend', { options }),
    getNewDramaCalendar: (options = {}) => safeInvoke('new_dramas_calendar', { options }),
    getNewDramaReservations: (options = {}) => safeInvoke('new_dramas_reservations', { options }),
    playSeries: payload => safeInvoke('play_series', { payload }),
    onNavigate: cb => subscribeEvent('navigate', cb),

    // 播放器剧集与进度
    getSeriesProgress: () => safeInvoke('get_series_progress'),
    warmSeriesProgress: seriesId => safeInvoke('warm_series_progress', { seriesId }),
    getSeriesEpisodes: seriesId => safeInvoke('get_series_episodes', { seriesId }),
    downloadSingleEpisode: (seriesId, vidIndex, quality, options = {}) =>
      safeInvoke('download_single_episode', { seriesId, vidIndex, quality, options }),
    downloadFollowingEpisodes: (seriesId, vidIndex, quality, options = {}) =>
      safeInvoke('download_following_episodes', { seriesId, vidIndex, quality, options }),
    savePlaybackPosition: (seriesId, vidIndex, currentTime, metadata = {}) =>
      safeInvoke('save_playback_position', { seriesId, vidIndex, currentTime, metadata }),
    getPlaybackPosition: seriesId => safeInvoke('get_playback_position', { seriesId }),

    // 观看记录
    getWatchHistory: () => safeInvoke('get_watch_history'),
    refreshWatchHistory: (options = {}) => safeInvoke('refresh_watch_history', { options }),
    checkWatchHistoryItem: seriesId => safeInvoke('check_watch_history_item', { seriesId }),
    acknowledgeWatchUpdates: (seriesId, snapshot) => safeInvoke('acknowledge_watch_updates', { seriesId, snapshot }),
    onWatchHistoryUpdated: cb => subscribeEvent('watch-history-updated', cb),
    onWatchHistoryProgress: cb => subscribeEvent('watch-history-progress', cb),

    // FFmpeg 状态与整剧合并
    getFfmpegStatus: () => safeInvoke('get_ffmpeg_status'),
    inspectMergeSeries: seriesId => safeInvoke('inspect_merge_series', { seriesId }),
    mergeSeries: (seriesId, outputName = '', options = {}) =>
      safeInvoke('merge_series', { seriesId, outputName, options }),
    mergeSeriesBatch: (seriesIds, options = {}) => safeInvoke('merge_series_batch', { seriesIds, options }),
    cancelMergeBatch: () => safeInvoke('cancel_merge_batch'),
    getMergeBatchStatus: () => safeInvoke('get_merge_batch_status'),
    onMergeBatchProgress: cb => subscribeEvent('merge-batch-progress', cb),
    cancelMerge: id => safeInvoke('cancel_merge', { id }),
    getMergeTasks: () => safeInvoke('get_merge_tasks'),
    deleteMergeTask: id => safeInvoke('delete_merge_task', { id }),
    onMergeProgress: cb => subscribeEvent('merge-progress', cb),
    onMergeTaskAdded: cb => subscribeEvent('merge-task-added', cb),
    onMergeCompleted: cb => subscribeEvent('merge-completed', cb),
    onMergeFailed: cb => subscribeEvent('merge-failed', cb),

    // 设置与窗口布局
    selectFolder: () => safeInvoke('select_folder').then(r => (typeof r === 'string' ? r : (r?.path || ''))),
    getWindowLayout: () => safeInvoke('get_window_layout'),
    setWindowLayout: mode => safeInvoke('set_window_layout', { mode }),
    setWindowButtonsVisible: () => Promise.resolve(),
    changeWindowZoom: direction => safeInvoke('change_window_zoom', { direction }),
    onInterfaceZoomChanged: cb => subscribeEvent('interface-zoom-changed', cb),
    getAlwaysOnTop: () => safeInvoke('get_always_on_top'),
    setAlwaysOnTop: value => safeInvoke('set_always_on_top', { value: Boolean(value) }),
    setEpisodePanelOpen: value => safeInvoke('set_episode_panel_open', { value: Boolean(value) }),
    getSettings: () => safeInvoke('get_settings'),
    saveSettings: settings => safeInvoke('save_settings', { settings }),
    detectHardwareEncoders: (options = {}) => safeInvoke('detect_hardware_encoders', { options }),
    onStorageError: cb => subscribeEvent('storage-error', cb),
    retrySaveStore: () => safeInvoke('retry_save_store'),

    // 网络代理
    getProxyStatus: () => safeInvoke('get_proxy_status'),
    testProxy: draft => safeInvoke('test_proxy', { draft }),

    // 诊断、重连与缓存统计
    relinkDownloads: customDir => safeInvoke('relink_downloads', { customDir }),
    diagnoseLocalPlay: () => safeInvoke('diagnose_local_play'),
    rotateDeviceFingerprint: () => safeInvoke('rotate_device_fingerprint'),
    fixLoopbackProxy: () => safeInvoke('fix_loopback_proxy'),
    openFirewallSettings: () => safeInvoke('open_firewall_settings'),
    getHevcCache: () => safeInvoke('hevc_cache_get'),
    setHevcCache: entry => safeInvoke('hevc_cache_set', { entry }),
    getMediaStreamStats: () => safeInvoke('media_stream_stats'),
    getSqliteStatus: () => safeInvoke('sqlite_status'),

    // 下载管理与文件清理
    getDownloadTasks: (options = {}) => safeInvoke('get_download_tasks', { options }),
    deleteTask: (taskId, options = {}) => safeInvoke('delete_task', { taskId, options }),
    deleteTasks: (taskIds, options = {}) => safeInvoke('delete_tasks', { taskIds, options }),
    deleteTaskWithFiles: (taskId, deleteFiles) => safeInvoke('delete_task', { taskId, options: { deleteFiles: Boolean(deleteFiles) } }),
    deleteTasksWithFiles: (taskIds, deleteFiles) => safeInvoke('delete_tasks', { taskIds, options: { deleteFiles: Boolean(deleteFiles) } }),
    deleteSeriesFiles: (seriesId, options = {}) => safeInvoke('delete_series_files', { seriesId, options }),
    deleteEpisodeFile: (seriesId, vidIndex) => safeInvoke('delete_episode_file', { seriesId, vidIndex }),
    getStorageUsage: () => safeInvoke('get_storage_usage'),
    deleteAllDownloaded: () => safeInvoke('delete_all_downloaded'),
    stopDownload: taskId => safeInvoke('stop_download', { taskId }),
    retryTask: taskId => safeInvoke('retry_task', { taskId }),
    retryTasks: taskIds => safeInvoke('retry_tasks', { taskIds }),
    openFolder: taskId => safeInvoke('open_folder', { taskId }),
    openExportFolder: dirPath => safeInvoke('open_export_folder', { dirPath }),
    showInFolder: filePath => safeInvoke('show_in_folder', { filePath }),
    openEpisodeExternal: (seriesId, vidIndex) => safeInvoke('open_episode_external', { seriesId, vidIndex }),
    pauseAll: () => safeInvoke('pause_all'),
    resumeAll: () => safeInvoke('resume_all'),
    getQueueStatus: () => safeInvoke('get_queue_status'),

    onDownloadProgress: cb => subscribeEvent('download-progress', cb),
    onDownloadTaskAdded: cb => subscribeEvent('download-task-added', cb),
    onDownloadCompleted: cb => subscribeEvent('download-completed', cb),
    onDownloadFailed: cb => subscribeEvent('download-failed', cb),
    onDownloadStopped: cb => subscribeEvent('download-stopped', cb),
    onDownloadQueueChanged: cb => subscribeEvent('download-queue-changed', cb),
  };
}
