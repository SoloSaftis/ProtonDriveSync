import { type DriveEvent, DriveEventType, type NodeEntity, NodeType } from '@protontech/drive-sdk';

import { type EventsSdk, readEvents, rootScope } from './describe';

function node(uid: string, name: string, type: NodeType, parentUid?: string): NodeEntity {
    return { uid, parentUid, name: { ok: true, value: name }, type, treeEventScopeId: 'vol' } as NodeEntity;
}

const ROOT = node('vol~root', 'root', NodeType.Folder);
const DOCS = node('vol~docs', 'Docs', NodeType.Folder, ROOT.uid);
const FILE = node('vol~file', 'note.txt', NodeType.File, DOCS.uid);
const PHOTO = node('vol~photo', 'photo.jpg', NodeType.File, 'vol~other');
const OTHER = node('vol~other', 'elsewhere', NodeType.Folder);
const NODES = new Map([ROOT, DOCS, FILE, PHOTO, OTHER].map((n) => [n.uid, n]));

function sdkWith(events: DriveEvent[], asked: (string | undefined)[] = []): EventsSdk {
    return {
        getMyFilesRootFolder: async () => ROOT,
        getNodeHierarchy: async (uid) => {
            const chain: NodeEntity[] = [];
            let next: string | undefined = typeof uid === 'string' ? uid : uid.uid;
            while (next) {
                const found = NODES.get(next);
                if (!found) {
                    throw new Error('Node not found');
                }
                chain.unshift(found);
                next = found.parentUid;
            }
            return chain;
        },
        async *iterateEvents(_scope, since) {
            asked.push(since);
            yield* events;
        },
    } as EventsSdk;
}

function nodeEvent(type: DriveEventType, nodeUid: string, eventId: string, parentNodeUid?: string): DriveEvent {
    if (type === DriveEventType.NodeDeleted) {
        return { type, nodeUid, parentNodeUid, eventId, treeEventScopeId: 'vol' };
    }
    return { type, nodeUid, parentNodeUid, eventId, treeEventScopeId: 'vol', isTrashed: false, isShared: false } as DriveEvent;
}

describe('readEvents', () => {
    it('gives only the position when no earlier position is known', async () => {
        const asked: (string | undefined)[] = [];
        const sdk = sdkWith([{ type: DriveEventType.FastForward, treeEventScopeId: 'vol', eventId: 'e9' }], asked);
        const { root, scope } = await rootScope(sdk);

        const batch = await readEvents(sdk, root, scope, undefined);

        expect(scope).toBe('vol');
        expect(asked).toEqual([undefined]);
        expect(batch).toEqual({ scope: 'vol', latestEventId: 'e9', refresh: false, removed: false, events: [] });
    });

    it('keeps the position when nothing came', async () => {
        const sdk = sdkWith([]);
        const batch = await readEvents(sdk, ROOT, 'vol', 'e5');
        expect(batch.latestEventId).toBe('e5');
        expect(batch.events).toEqual([]);
    });

    it('names each change by its path below the root folder', async () => {
        const sdk = sdkWith([
            nodeEvent(DriveEventType.NodeCreated, FILE.uid, 'e6', DOCS.uid),
            nodeEvent(DriveEventType.NodeUpdated, DOCS.uid, 'e7', ROOT.uid),
        ]);

        const batch = await readEvents(sdk, ROOT, 'vol', 'e5', true);

        expect(batch.latestEventId).toBe('e7');
        expect(batch.events).toEqual([
            {
                eventId: 'e6',
                type: 'node_created',
                nodeUid: FILE.uid,
                parentNodeUid: DOCS.uid,
                isTrashed: false,
                nodeType: 'file',
                path: '/my-files/Docs/note.txt',
            },
            {
                eventId: 'e7',
                type: 'node_updated',
                nodeUid: DOCS.uid,
                parentNodeUid: ROOT.uid,
                isTrashed: false,
                nodeType: 'folder',
                path: '/my-files/Docs',
            },
        ]);
    });

    it('gives a deleted or unreadable node by its ids only', async () => {
        const sdk = sdkWith([
            nodeEvent(DriveEventType.NodeDeleted, 'vol~gone', 'e6', DOCS.uid),
            nodeEvent(DriveEventType.NodeUpdated, 'vol~missing', 'e7', DOCS.uid),
            nodeEvent(DriveEventType.NodeUpdated, PHOTO.uid, 'e8', OTHER.uid),
        ]);

        const batch = await readEvents(sdk, ROOT, 'vol', 'e5', true);

        expect(batch.latestEventId).toBe('e8');
        expect(batch.events.map((e) => [e.nodeUid, e.path, e.unresolved])).toEqual([
            ['vol~gone', undefined, 'deleted'],
            ['vol~missing', undefined, 'Node not found'],
            [PHOTO.uid, undefined, 'outside the root folder'],
        ]);
        expect(batch.events[0]!.parentNodeUid).toBe(DOCS.uid);
    });

    it('gives only the ids when paths are not asked for, and asks Drive about no node', async () => {
        const sdk = sdkWith([
            nodeEvent(DriveEventType.NodeCreated, FILE.uid, 'e6', DOCS.uid),
            nodeEvent(DriveEventType.NodeDeleted, 'vol~gone', 'e7', DOCS.uid),
        ]);
        sdk.getNodeHierarchy = async () => {
            throw new Error('not to be asked');
        };

        const batch = await readEvents(sdk, ROOT, 'vol', 'e5');

        expect(batch.latestEventId).toBe('e7');
        expect(batch.events).toEqual([
            { eventId: 'e6', type: 'node_created', nodeUid: FILE.uid, parentNodeUid: DOCS.uid, isTrashed: false },
            { eventId: 'e7', type: 'node_deleted', nodeUid: 'vol~gone', parentNodeUid: DOCS.uid },
        ]);
    });

    it('says when everything must be listed again, and when the scope is gone', async () => {
        const refresh = await readEvents(
            sdkWith([{ type: DriveEventType.TreeRefresh, treeEventScopeId: 'vol', eventId: 'e20' }]),
            ROOT,
            'vol',
            'e5',
        );
        expect(refresh).toMatchObject({ refresh: true, removed: false, latestEventId: 'e20' });

        const removed = await readEvents(
            sdkWith([{ type: DriveEventType.TreeRemove, treeEventScopeId: 'vol', eventId: 'none' }]),
            ROOT,
            'vol',
            'e5',
        );
        expect(removed).toMatchObject({ removed: true, latestEventId: 'e5' });
    });
});
