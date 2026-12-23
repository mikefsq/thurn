# Copyright 2026 Thurn contributors
# Distributed under the terms of the GNU General Public License v3

EAPI=8

# Keep in sync with workspace.package.rust-version in Cargo.toml.
RUST_MIN_VER="1.96.0"

inherit cargo cmake desktop git-r3 xdg

DESCRIPTION="Desktop and terminal clients for mail, calendars, and contacts"
HOMEPAGE="https://github.com/mikefsq/thurn"
EGIT_REPO_URI="https://github.com/mikefsq/thurn.git"

LICENSE="GPL-3+"
# Rust dependencies, bundled SQLite, and AppStream metadata.
LICENSE+="
	0BSD Apache-2.0 Apache-2.0-with-LLVM-exceptions BSD BSD-2 Boost-1.0
	CC0-1.0 CDLA-Permissive-2.0 ISC LGPL-2.1 MIT MPL-2.0 public-domain
	Unicode-3.0 Unlicense ZLIB
"
SLOT="0"
IUSE="+blitz kde"

# Keep native requirements aligned with packaging/debian/build-deps.txt, scripts/check-deps.sh,
# macos.yml and windows.yml.
DEPEND="
	>=app-crypt/gpgme-1.24.2:=
	dev-libs/libical:=
	media-libs/fontconfig
	kde? (
		>=dev-qt/qtbase-6.6:6[dbus]
		>=dev-qt/qtdeclarative-6.6:6
		kde-frameworks/kconfig:6[dbus]
		kde-frameworks/kdeclarative:6
	)
"
# The plugin is loaded by plasma-workspace, but Thurn runs without it.
# Slint loads the display libraries at run time.
RDEPEND="${DEPEND}
	app-crypt/gnupg
	dev-libs/wayland
	x11-libs/libX11
	x11-libs/libXcursor
	x11-libs/libXi
	x11-libs/libxkbcommon[X]
	blitz? ( sys-apps/bubblewrap )
	kde? (
		kde-frameworks/kcmutils:6
		kde-frameworks/kirigami:6
	)
"
BDEPEND="
	virtual/pkgconfig
	kde? ( kde-frameworks/extra-cmake-modules )
"

src_unpack() {
	git-r3_src_unpack
	# Fetch dependencies from the checked-out workspace.
	cd "${S}" || die
	cargo_live_src_unpack
}

src_prepare() {
	# Use the linker selected by Portage.
	rm -f .cargo/config.toml || die
	default
	if use kde; then
		CMAKE_USE_DIR="${S}/packaging/plasma-calendar"
		BUILD_DIR="${WORKDIR}/plasma-calendar_build"
		cmake_prepare
	fi
}

src_configure() {
	# Preserve debug information for Portage to split during installation.
	export CARGO_PROFILE_RELEASE_STRIP=false
	cargo_src_configure --workspace $(usev !blitz "--no-default-features --exclude thurn-blitz")
	if use kde; then
		# Plasma searches only Qt's own plugin and QML directories.
		local mycmakeargs=( -DKDE_INSTALL_USE_QT_SYS_PATHS=ON )
		cmake_src_configure
	fi
}

src_compile() {
	# Record build metadata for the version display and About dialog.
	export THURN_GIT_HASH="${EGIT_VERSION:0:12}"
	export THURN_GIT_TAG="$(git -C "${S}" describe --tags --abbrev=0 2>/dev/null || echo none)"
	# Use the requested branch because git-r3 checks out a detached commit.
	export THURN_GIT_BRANCH="${EGIT_BRANCH:-main}"
	export THURN_BUILD_DATE="$(date -u '+%Y-%m-%d %H:%M UTC')"
	cargo_src_compile
	NO_GZIP=1 sh packaging/manpages.sh "$(cargo_target_dir)" "${T}" || die
	if use kde; then
		cmake_src_compile
	fi
}

src_test() {
	cargo_src_test
	# Tests replace thurn-cli with a test-support build. Put release one back.
	cargo_src_compile
}

src_install() {
	newbin "$(cargo_target_dir)"/thurn-slint thurn
	dobin "$(cargo_target_dir)"/thurn-cli
	domenu packaging/dev.thurn.Mail.desktop
	doicon -s scalable packaging/dev.thurn.Mail.svg
	insinto /usr/share/metainfo
	doins packaging/dev.thurn.Mail.metainfo.xml
	insinto /usr/share/thurn
	doins packaging/rules.toml
	doman "${T}"/thurn.1 "${T}"/thurn-cli.1
	dodoc LICENSE
	if use kde; then
		cmake_src_install
	fi
}

pkg_postinst() {
	xdg_pkg_postinst
	elog "To use Thurn for mail links, choose it as your default email application."
	elog "or run: xdg-mime default dev.thurn.Mail.desktop x-scheme-handler/mailto message/rfc822"
	if use kde; then
		elog "To show Thurn's calendars in Plasma's clock, restart plasmashell and"
		elog "enable Thurn under Calendar in the clock's settings."
	fi
}
