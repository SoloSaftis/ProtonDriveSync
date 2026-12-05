// Dolphin/KIO overlay-icon plugin: sync status emblems for the folders kept in
// sync by proton-drive-sync.
//
// KOverlayIconPlugin is a C++ interface, so this file has to be C++. It only
// holds the Qt plumbing (file watching, the worker thread, telling the view
// about changes). Every decision about what state a file or folder is in is
// made by the Rust crate pds-status through the C interface in pds_overlay.h.
#include <KOverlayIconPlugin>

#include <QDateTime>
#include <QDir>
#include <QFile>
#include <QFileInfo>
#include <QFileSystemWatcher>
#include <QHash>
#include <QThreadPool>
#include <QTimer>
#include <QUrl>

#include <memory>

#include "pds_overlay.h"

namespace
{
struct StateDeleter {
    void operator()(PdsState *p) const
    {
        pds_state_free(p);
    }
};
struct ScanDeleter {
    void operator()(PdsScan *p) const
    {
        pds_scan_free(p);
    }
};
using StatePtr = std::shared_ptr<PdsState>;
using ScanPtr = std::shared_ptr<PdsScan>;

StatePtr readState(const QByteArray &stateDir)
{
    return StatePtr(pds_state_read(stateDir.constData()), StateDeleter());
}
}

class ProtonDriveSyncOverlay : public KOverlayIconPlugin
{
    Q_OBJECT
    Q_PLUGIN_METADATA(IID "org.kde.overlayicon.protondrivesync" FILE "protondrivesync.json")

public:
    explicit ProtonDriveSyncOverlay(QObject *parent = nullptr)
        : KOverlayIconPlugin(parent)
    {
        const QByteArray env = qgetenv("PROTON_SYNC_STATE");
        m_stateDir = env.isEmpty() ? QDir::homePath() + QStringLiteral("/.local/state/proton-drive-sync") : QString::fromLocal8Bit(env);
        m_pool.setMaxThreadCount(1);
        connect(&m_watcher, &QFileSystemWatcher::directoryChanged, this, &ProtonDriveSyncOverlay::stateChanged);
        // keep emblems that are on screen up to date while somebody is looking
        connect(&m_timer, &QTimer::timeout, this, [this] {
            if (QDateTime::currentMSecsSinceEpoch() - m_lastQuery < 10 * 60 * 1000) {
                scheduleScan();
            }
        });
        m_timer.start(30000);
        reload();
        scheduleScan();
    }

    ~ProtonDriveSyncOverlay() override
    {
        m_pool.waitForDone(); // the worker posts its result to this object
    }

    QStringList getOverlays(const QUrl &url) override
    {
        if (!url.isLocalFile()) {
            return {};
        }
        const qint64 now = QDateTime::currentMSecsSinceEpoch();
        if (now - m_lastRead > 2000) {
            reload();
        }
        const QByteArray path = QFile::encodeName(QDir::cleanPath(url.toLocalFile()));
        if (!pds_state_contains(m_state.get(), path.constData())) {
            return {};
        }
        m_lastQuery = now;
        bool unknownDir = false;
        const QStringList overlays = compute(path, &unknownDir);
        if (m_seen.size() > 20000) {
            m_seen.clear();
        }
        m_seen.insert(url, overlays);
        // a folder not scanned yet gets its emblem when the scan is done
        if (now - m_lastScanEnd > (unknownDir ? 1000 : pds_state_any_syncing(m_state.get()) ? 5000 : 30000)) {
            scheduleScan();
        }
        return overlays;
    }

private:
    // Reads the small state files (cheap) and watches the directories they are in.
    // Returns true if anything changed.
    bool reload()
    {
        m_lastRead = QDateTime::currentMSecsSinceEpoch();
        QStringList dirs{m_stateDir, m_stateDir + QStringLiteral("/pairs")};
        const QDir pairs(dirs.at(1));
        for (const QString &name : pairs.entryList(QDir::Dirs | QDir::NoDotAndDotDot)) {
            dirs.append(pairs.filePath(name));
        }
        const QStringList watched = m_watcher.directories();
        for (const QString &dir : std::as_const(dirs)) {
            if (!watched.contains(dir) && QFileInfo(dir).isDir()) {
                m_watcher.addPath(dir);
            }
        }
        StatePtr state = readState(QFile::encodeName(m_stateDir));
        const bool changed = !pds_state_equal(state.get(), m_state.get());
        m_state = std::move(state);
        return changed;
    }

    // `path` is a clean, encoded path inside a synced folder
    QStringList compute(const QByteArray &path, bool *unknownDir = nullptr) const
    {
        const int state = pds_query(m_state.get(), m_scan.get(), path.constData(), QDateTime::currentSecsSinceEpoch());
        if (state == PDS_UNKNOWN_DIR && unknownDir) {
            *unknownDir = true;
        }
        static const char *const names[] = {"synced", "syncing", "failed", "paused"};
        if (state < 0 || state > 3) {
            return {};
        }
        return {QStringLiteral("emblem-protonsync-") + QLatin1String(names[state])};
    }

    void scheduleScan()
    {
        if (pds_state_root_count(m_state.get()) == 0) {
            return;
        }
        if (m_scanRunning) {
            m_scanAgain = true;
            return;
        }
        m_scanRunning = true;
        const QByteArray stateDir = QFile::encodeName(m_stateDir);
        m_pool.start([this, stateDir] {
            StatePtr state = readState(stateDir);
            ScanPtr scan(pds_scan_run(state.get(), QDateTime::currentSecsSinceEpoch()), ScanDeleter());
            QMetaObject::invokeMethod(
                this,
                [this, state, scan] {
                    scanDone(state, scan);
                },
                Qt::QueuedConnection);
        });
    }

    void scanDone(const StatePtr &state, const ScanPtr &scan)
    {
        m_state = state;
        m_scan = scan;
        m_lastRead = QDateTime::currentMSecsSinceEpoch();
        m_scanRunning = false;
        m_lastScanEnd = m_lastRead;
        refreshSeen();
        if (m_scanAgain) {
            m_scanAgain = false;
            scheduleScan();
        }
    }

    // Tell the view about every emblem that is no longer what it was given.
    void refreshSeen()
    {
        QList<QPair<QUrl, QStringList>> changes;
        for (auto it = m_seen.begin(); it != m_seen.end(); ++it) {
            const QByteArray path = QFile::encodeName(QDir::cleanPath(it.key().toLocalFile()));
            const QStringList now = compute(path);
            if (now != it.value()) {
                it.value() = now;
                changes.append({it.key(), now});
            }
        }
        for (const auto &c : std::as_const(changes)) {
            Q_EMIT overlaysChanged(c.first, c.second);
        }
    }

    void stateChanged()
    {
        reload();
        refreshSeen();
        scheduleScan();
    }

    QString m_stateDir;
    StatePtr m_state; // what the engine last said; never null after the constructor
    ScanPtr m_scan; // folder states from the last scan; null until the first one is done
    qint64 m_lastRead = 0;
    qint64 m_lastQuery = 0;
    qint64 m_lastScanEnd = 0;
    bool m_scanRunning = false;
    bool m_scanAgain = false;
    QHash<QUrl, QStringList> m_seen; // what the view was last told
    QFileSystemWatcher m_watcher;
    QTimer m_timer;
    QThreadPool m_pool;
};

#include "protondrivesync.moc"
