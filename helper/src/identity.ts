// Set by the build (scripts/build-cli.mjs, from HELPER_NAME).
declare const HELPER_NAME: string | undefined;

/**
 * The name of this build's data folders and of its entry in the secret store.
 * Never those of Proton's CLI: this build's cache, event positions, locks and
 * login are its own, and a login here never replaces the login of Proton's CLI.
 */
export const DATA_NAME: string =
    typeof HELPER_NAME === 'string' && HELPER_NAME.length > 0 ? HELPER_NAME : 'proton-drive-sync-events';
