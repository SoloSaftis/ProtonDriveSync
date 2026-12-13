import { ValidationError } from '@protontech/drive-sdk';

import { type ActionArgs, type Command, type Options, sanitizeTerminalText } from '../../cli';
import { readEvents, rootScope } from './describe';

export class CommandEventsWatch implements Command {
    group = 'events';
    name = 'watch';
    help =
        'Prints each change in your root folder as one JSON line, as it comes. Asks Drive at the rate the SDK sets (every 30 seconds). Stops on Ctrl-C.';
    options: Options = {
        since: {
            type: 'string',
            short: 's',
            default: '',
            help: 'The latestEventId an earlier call gave. Without it, only changes from now on are printed.',
        },
        for: {
            type: 'string',
            short: 'f',
            default: '',
            help: 'Stop after this many seconds.',
        },
        paths: {
            type: 'boolean',
            short: 'p',
            default: false,
            help: 'Also tell the type and the path of each changed item (asks Drive about each).',
        },
    };

    async action({ sdk, options }: ActionArgs) {
        const seconds = options.for ? Number(options.for) : undefined;
        if (seconds !== undefined && !(seconds > 0)) {
            throw new ValidationError(`Invalid --for: ${options.for}`);
        }

        const { root, scope } = await rootScope(sdk);
        const abort = new AbortController();
        let position: string | undefined = options.since || undefined;

        const look = async () => {
            if (abort.signal.aborted) {
                return;
            }
            try {
                const batch = await readEvents(sdk, root, scope, position, !!options.paths, abort.signal);
                for (const event of batch.events) {
                    print({ ...event, at: new Date().toISOString() });
                }
                if (batch.refresh) {
                    print({ type: 'refresh', eventId: batch.latestEventId, at: new Date().toISOString() });
                }
                if (batch.removed) {
                    print({ type: 'removed', at: new Date().toISOString() });
                    abort.abort();
                    return;
                }
                if (batch.latestEventId !== position) {
                    position = batch.latestEventId;
                    print({ type: 'position', eventId: position, at: new Date().toISOString() });
                }
            } catch (error: unknown) {
                if (!abort.signal.aborted) {
                    // The next look asks again from the same position.
                    console.error(sanitizeTerminalText(error instanceof Error ? error.message : String(error)));
                }
            }
        };

        const scheduler = await sdk.getEventScheduler(look);
        const stop = () => abort.abort();
        process.once('SIGINT', stop);
        process.once('SIGTERM', stop);
        const timer = seconds === undefined ? undefined : setTimeout(stop, seconds * 1000);
        try {
            // Looks at once, then on the SDK's own timer.
            scheduler.addScope(scope);
            await new Promise<void>((resolve) => {
                if (abort.signal.aborted) {
                    resolve();
                } else {
                    abort.signal.addEventListener('abort', () => resolve(), { once: true });
                }
            });
        } finally {
            scheduler.removeScope(scope);
            clearTimeout(timer);
            process.off('SIGINT', stop);
            process.off('SIGTERM', stop);
        }
    }
}

function print(line: object) {
    console.log(sanitizeTerminalText(JSON.stringify(line)));
}
