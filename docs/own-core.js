import { coreBytes, openCore } from './core.js';

export const bytes = await coreBytes();
export const core = await openCore(bytes);
export const constants = core.constants();
