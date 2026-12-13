import { type ActionArgs, type Command, type Options, printObject } from '../../cli';
import { readEvents, rootScope } from './describe';

export class CommandEventsList implements Command {
    group = 'events';
    name = 'list';
    help =
        'Lists what changed in your root folder after the given position. Without --since it only tells the current position.';
    options: Options = {
        since: {
            type: 'string',
            short: 's',
            default: '',
            help: 'The latestEventId an earlier call gave.',
        },
        paths: {
            type: 'boolean',
            short: 'p',
            default: false,
            help: 'Also tell the type and the path of each changed item (asks Drive about each).',
        },
    };

    async action({ sdk, options: { json, since, paths } }: ActionArgs) {
        const { root, scope } = await rootScope(sdk);
        const batch = await readEvents(sdk, root, scope, since || undefined, !!paths);
        printObject(batch, json);
    }
}
