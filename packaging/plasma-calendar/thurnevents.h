#pragma once

#include <CalendarEvents/CalendarEventsPlugin>

#include <KConfigWatcher>
#include <QDBusServiceWatcher>
#include <QDate>
#include <QTimer>

// Shows Thurn's events and task deadlines in Plasma's calendar.
// Thurn answers over D-Bus; this plugin only relays rows it already
// split by day, so it never reads Thurn's database.
class ThurnEventsPlugin : public CalendarEvents::CalendarEventsPlugin
{
    Q_OBJECT
    Q_PLUGIN_METADATA(IID "org.kde.CalendarEventsPlugin" FILE "thurnevents.json")
    Q_INTERFACES(CalendarEvents::CalendarEventsPlugin)

public:
    explicit ThurnEventsPlugin(QObject *parent = nullptr);

    void loadEventsForDateRange(const QDate &startDate, const QDate &endDate) override;

private Q_SLOTS:
    void scheduleReload();

private:
    void fetch(bool replace);
    void clear();
    void removeRows();

    QDate m_start;
    QDate m_end;
    // Replies for an older range or request are ignored.
    quint64 m_request = 0;
    // Whether Plasma holds rows that a refresh has to remove first.
    bool m_shown = false;
    QByteArray m_fingerprint;
    QTimer m_reload;
    QDBusServiceWatcher m_watcher;
    KConfigWatcher::Ptr m_settings;
};
