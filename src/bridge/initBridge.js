import { createTauriElectronBridge } from './tauriElectronBridge';

if (typeof window !== 'undefined' && !window.electronAPI) {
  window.electronAPI = createTauriElectronBridge();
}
