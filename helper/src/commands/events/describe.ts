import { type DriveEvent, DriveEventType, type NodeEntity, type ProtonDriveClient } from '@protontech/drive-sdk';

import { getName } from '../../cli/node';

/** The part of the SDK the events commands use. */
export type EventsSdk = Pick<ProtonDriveClient, 'getMyFilesRootFolder' | 'getNodeHierarchy' | 'iterateEvents'>;

/** One change on Drive, as another program reads it. */
export interface DescribedEvent {
    eventId: string;
    type: DriveEventType;
    nodeUid?: string;
    parentNodeUid?: string;
    isTrashed?: boolean;
    /** With `paths`: `file` or `folder`, when the node could still be read. */
    nodeType?: string;
    /** With `paths`: the path below `/my-files`, when the node is in the root folder and could still be read. */
    path?: string;
    /** With `paths`: why there is no path (the node is gone, or it is outside the root folder). */
    unresolved?: string;
}

/** What one look at the change stream gave. */
export interface EventsBatch {
    scope: string;
    /** The position to ask from next time. Unchanged when nothing came. */
    latestEventId: string;
    /** Drive says too much was missed: forget what you know and list everything again. */
    refresh: boolean;
    /** The scope is gone: stop asking. */
    removed: boolean;
    events: DescribedEvent[];
}

/** Returns the event scope of the root folder, and the root folder itself. */
export async function rootScope(sdk: EventsSdk): Promise<{ root: NodeEntity; scope: string }> {
    const root = await sdk.getMyFilesRootFolder();
    return { root, scope: root.treeEventScopeId };
}

/**
 * Reads the changes after `since` in `scope`. Without `since` it only returns
 * where the stream is now: nothing before that point is given.
 *
 * `paths`: also look up where each changed node is (its type and path).
 * That asks Drive about every node the cache does not hold, so a program
 * that knows the nodes by their ids leaves it off.
 */
export async function readEvents(
    sdk: EventsSdk,
    root: NodeEntity,
    scope: string,
    since: string | undefined,
    paths: boolean = false,
    signal?: AbortSignal,
): Promise<EventsBatch> {
    const batch: EventsBatch = { scope, latestEventId: since ?? '', refresh: false, removed: false, events: [] };
    for await (const event of sdk.iterateEvents(scope, since, signal)) {
        switch (event.type) {
            case DriveEventType.TreeRemove:
                batch.removed = true;
                return batch;
            case DriveEventType.TreeRefresh:
                batch.refresh = true;
                batch.latestEventId = event.eventId;
                break;
            case DriveEventType.FastForward:
                batch.latestEventId = event.eventId;
                break;
            case DriveEventType.NodeCreated:
            case DriveEventType.NodeUpdated:
            case DriveEventType.NodeDeleted:
                batch.events.push(await describe(sdk, root, event, paths));
                batch.latestEventId = event.eventId;
                break;
            default:
                // Not about a file or folder in this scope.
                break;
        }
    }
    return batch;
}

async function describe(sdk: EventsSdk, root: NodeEntity, event: DriveEvent, paths: boolean): Promise<DescribedEvent> {
    if (
        event.type !== DriveEventType.NodeCreated &&
        event.type !== DriveEventType.NodeUpdated &&
        event.type !== DriveEventType.NodeDeleted
    ) {
        throw new Error(`Not a node event: ${event.type}`);
    }
    const described: DescribedEvent = {
        eventId: event.eventId,
        type: event.type,
        nodeUid: event.nodeUid,
        parentNodeUid: event.parentNodeUid,
    };
    if (event.type === DriveEventType.NodeDeleted) {
        if (paths) {
            described.unresolved = 'deleted';
        }
        return described;
    }
    described.isTrashed = event.isTrashed;
    if (!paths) {
        return described;
    }
    try {
        const hierarchy = await sdk.getNodeHierarchy(event.nodeUid);
        const node = hierarchy[hierarchy.length - 1]!;
        described.nodeType = node.type;
        if (hierarchy[0]!.uid === root.uid) {
            described.path = ['/my-files', ...hierarchy.slice(1).map(getName)].join('/');
        } else {
            described.unresolved = 'outside the root folder';
        }
    } catch (error: unknown) {
        // A node that was changed and then deleted can no longer be read.
        described.unresolved = error instanceof Error ? error.message : String(error);
    }
    return described;
}
