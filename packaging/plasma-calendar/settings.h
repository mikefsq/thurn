#pragma once

#include <KConfigGroup>
#include <KSharedConfig>
#include <QString>

// Shared by the plugin and its settings page.
namespace Thurn
{
using namespace Qt::StringLiterals;

inline const QString Service = u"dev.thurn.Mail"_s;
inline const QString Path = u"/dev/thurn/Mail/Calendar"_s;
inline const QString Interface = u"dev.thurn.Calendar1"_s;

inline KSharedConfig::Ptr config()
{
    return KSharedConfig::openConfig(u"plasma_calendar_thurn"_s, KConfig::SimpleConfig);
}

inline KConfigGroup settings()
{
    return config()->group(u"General"_s);
}

// Show the calendars ticked in Thurn, or only those in the Calendars entry.
inline constexpr char FollowKey[] = "FollowThurn";
inline constexpr char CalendarsKey[] = "Calendars";
}
