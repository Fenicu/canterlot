//! Выпускные рубильники возможностей.
//!
//! Значение — часть кода, а не настройка: среда, аргументы, `worker.toml` и
//! набор features его не меняют. Тестовый шов компилируется только с
//! feature `test-seams` и требует явного вызова: сборка `--all-features`
//! сама по себе ничего не меняет.

/// Каталог навыков проекта живого чата отложен до следующего выпуска.
pub const PROJECT_SKILLS_CATALOG_RELEASED: bool = false;
/// Объявления именованных профилей Go включены в выпуске.
pub const GO_DECLARATIONS_RELEASED: bool = true;
/// Именованное исполнение Go включено в выпуске.
pub const GO_EXECUTION_RELEASED: bool = true;
/// Согласование прямого опроса и подавление старого канала Go включены в выпуске.
pub const GO_USAGE_POLL_RELEASED: bool = true;
/// Выпуск поддерживает нативные команды Go. Запуск требует подтверждённой пары.
pub const GO_NATIVE_EXECUTION_RELEASED: bool = true;

/// Набор рубильников, с которым работает выпускной код.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReleaseGates {
    project_skills_catalog: bool,
    go_declarations: bool,
    go_execution: bool,
    go_usage_poll: bool,
    go_native_execution: bool,
    go_native_input_reconcile: bool,
}

impl ReleaseGates {
    /// Выпуск поддерживает профили Go. Сверка ввода и каталог навыков проекта закрыты.
    pub const RELEASE: Self = Self {
        project_skills_catalog: PROJECT_SKILLS_CATALOG_RELEASED,
        go_declarations: GO_DECLARATIONS_RELEASED,
        go_execution: GO_EXECUTION_RELEASED,
        go_usage_poll: GO_USAGE_POLL_RELEASED,
        go_native_execution: GO_NATIVE_EXECUTION_RELEASED,
        go_native_input_reconcile: false,
    };

    pub const fn project_skills_catalog(self) -> bool {
        self.project_skills_catalog
    }

    pub const fn go_declarations(self) -> bool {
        self.go_declarations
    }

    /// Именованное исполнение Go открывается выпускным рубильником; среда,
    /// конфиг и аргументы его не меняют.
    pub const fn go_execution(self) -> bool {
        self.go_execution
    }

    /// Согласование именованного опроса Go и подавление старого опроса
    /// OpenCode Go открываются выпускным рубильником прямого опроса.
    pub const fn go_usage_poll(self) -> bool {
        self.go_usage_poll
    }

    /// Нативные команды Go требуют отдельного рубильника; прежние возможности
    /// Go его не открывают и сами по себе права запуска не дают.
    pub const fn go_native_execution(self) -> bool {
        self.go_native_execution
    }

    /// Сверка после потери квитанции доступна только на стенде.
    /// Обычный ввод с проверкой готовности её не разрешает.
    pub const fn go_native_input_reconcile(self) -> bool {
        self.go_native_input_reconcile
    }

    /// Совместный хаб-рубильник прямого опроса именованных пар: объявления и
    /// опрос должны быть открыты вместе, частичная настройка не открывает.
    pub const fn go_direct_poll(self) -> bool {
        self.go_declarations && self.go_usage_poll
    }

    /// Тестовый шов явно выключенных рубильников Go для отрицательных проверок.
    #[cfg(feature = "test-seams")]
    pub const fn tests_with_go_off() -> Self {
        Self {
            project_skills_catalog: false,
            go_declarations: false,
            go_execution: false,
            go_usage_poll: false,
            go_native_execution: false,
            go_native_input_reconcile: false,
        }
    }

    /// Тестовый шов: только тесты, доказывающие положительный путь.
    #[cfg(feature = "test-seams")]
    pub const fn tests_with_project_skills_catalog() -> Self {
        Self {
            project_skills_catalog: true,
            go_declarations: false,
            go_execution: false,
            go_usage_poll: false,
            go_native_execution: false,
            go_native_input_reconcile: false,
        }
    }

    /// Тестовый шов положительного пути объявлений Go.
    #[cfg(feature = "test-seams")]
    pub const fn tests_with_go_declarations() -> Self {
        Self {
            project_skills_catalog: false,
            go_declarations: true,
            go_execution: false,
            go_usage_poll: false,
            go_native_execution: false,
            go_native_input_reconcile: false,
        }
    }

    /// Тестовый шов именованного исполнения Go.
    #[cfg(feature = "test-seams")]
    pub const fn tests_with_go_execution() -> Self {
        Self {
            project_skills_catalog: false,
            go_declarations: false,
            go_execution: true,
            go_usage_poll: false,
            go_native_execution: false,
            go_native_input_reconcile: false,
        }
    }

    /// Тестовый шов согласования именованного опроса Go и подавления старого канала.
    #[cfg(feature = "test-seams")]
    pub const fn tests_with_go_usage_poll() -> Self {
        Self {
            project_skills_catalog: false,
            go_declarations: false,
            go_execution: false,
            go_usage_poll: true,
            go_native_execution: false,
            go_native_input_reconcile: false,
        }
    }

    /// Тестовый шов совместного хаба: объявления и прямой опрос включены вместе.
    #[cfg(feature = "test-seams")]
    pub const fn tests_with_go_declarations_and_usage_poll() -> Self {
        Self {
            project_skills_catalog: false,
            go_declarations: true,
            go_execution: false,
            go_usage_poll: true,
            go_native_execution: false,
            go_native_input_reconcile: false,
        }
    }

    /// В сквозной проверке ввода отчёт о каталоге и проба идут по одному соединению.
    #[cfg(feature = "test-seams")]
    pub const fn tests_with_native_input_and_catalog() -> Self {
        Self {
            go_declarations: true,
            ..Self::tests_with_go_native_execution()
        }
    }

    /// Предыдущий набор возможностей Go без нативного запуска.
    #[cfg(feature = "test-seams")]
    pub const fn tests_without_go_native_execution() -> Self {
        Self {
            go_native_execution: false,
            ..Self::RELEASE
        }
    }

    /// Проверка полного перехода через HTTP с прямым опросом и нативным вводом.
    #[cfg(feature = "test-seams")]
    pub const fn tests_with_native_and_direct_poll() -> Self {
        Self {
            go_native_execution: true,
            ..Self::RELEASE
        }
    }

    /// Стенд нативного запуска и сверки ввода после отдельного согласования.
    /// Прежние рубильники Go остаются закрытыми.
    #[cfg(feature = "test-seams")]
    pub const fn tests_with_go_native_execution() -> Self {
        Self {
            project_skills_catalog: false,
            go_declarations: false,
            go_execution: false,
            go_usage_poll: false,
            go_native_execution: true,
            go_native_input_reconcile: true,
        }
    }
}

impl Default for ReleaseGates {
    fn default() -> Self {
        Self::RELEASE
    }
}

#[cfg(test)]
mod tests {
    use super::ReleaseGates;

    #[test]
    fn release_enables_go_and_leaves_project_skills_catalog_off() {
        assert_eq!(ReleaseGates::RELEASE, ReleaseGates::default());
        assert!(!ReleaseGates::RELEASE.go_native_input_reconcile());
        assert!(!ReleaseGates::RELEASE.project_skills_catalog());
        assert!(ReleaseGates::RELEASE.go_declarations());
        assert!(ReleaseGates::RELEASE.go_execution());
        assert!(ReleaseGates::RELEASE.go_usage_poll());
        assert!(ReleaseGates::RELEASE.go_native_execution());
        assert!(ReleaseGates::RELEASE.go_direct_poll());
        assert!(!ReleaseGates::default().project_skills_catalog());
        assert!(ReleaseGates::default().go_declarations());
        assert!(ReleaseGates::default().go_execution());
        assert!(ReleaseGates::default().go_usage_poll());
        assert!(ReleaseGates::default().go_native_execution());
        assert!(ReleaseGates::default().go_direct_poll());
    }

    #[cfg(feature = "test-seams")]
    #[test]
    fn go_execution_test_seam_is_explicit_and_release_enables_go() {
        assert!(ReleaseGates::tests_with_go_execution().go_execution());
        assert!(!ReleaseGates::tests_with_go_execution().project_skills_catalog());
        assert!(!ReleaseGates::tests_with_project_skills_catalog().go_execution());
        assert!(ReleaseGates::RELEASE.go_execution());
        assert!(!ReleaseGates::tests_with_go_execution().go_usage_poll());
    }

    #[cfg(feature = "test-seams")]
    #[test]
    fn go_usage_poll_test_seam_is_explicit_and_release_enables_go() {
        assert!(ReleaseGates::tests_with_go_usage_poll().go_usage_poll());
        assert!(!ReleaseGates::tests_with_go_usage_poll().project_skills_catalog());
        assert!(!ReleaseGates::tests_with_go_usage_poll().go_declarations());
        assert!(!ReleaseGates::tests_with_go_usage_poll().go_execution());
        assert!(!ReleaseGates::tests_with_go_execution().go_usage_poll());
        assert!(ReleaseGates::RELEASE.go_usage_poll());
    }

    #[cfg(feature = "test-seams")]
    #[test]
    fn combined_go_declarations_and_usage_poll_seam_stays_explicit() {
        let combined = ReleaseGates::tests_with_go_declarations_and_usage_poll();
        assert!(combined.go_declarations());
        assert!(combined.go_usage_poll());
        assert!(combined.go_direct_poll());
        assert!(!combined.project_skills_catalog());
        assert!(!combined.go_execution());
        assert!(!ReleaseGates::tests_with_go_declarations().go_usage_poll());
        assert!(!ReleaseGates::tests_with_go_declarations().go_direct_poll());
        assert!(!ReleaseGates::tests_with_go_usage_poll().go_declarations());
        assert!(!ReleaseGates::tests_with_go_usage_poll().go_direct_poll());
        assert!(ReleaseGates::RELEASE.go_direct_poll());
    }

    #[cfg(feature = "test-seams")]
    #[test]
    fn go_off_seam_is_explicit_and_does_not_change_release_defaults() {
        let off = ReleaseGates::tests_with_go_off();
        assert!(!off.project_skills_catalog());
        assert!(!off.go_declarations());
        assert!(!off.go_execution());
        assert!(!off.go_usage_poll());
        assert!(!off.go_native_execution());
        assert!(!off.go_direct_poll());
        assert!(!ReleaseGates::RELEASE.project_skills_catalog());
        assert!(ReleaseGates::RELEASE.go_declarations());
        assert!(ReleaseGates::RELEASE.go_execution());
        assert!(ReleaseGates::RELEASE.go_usage_poll());
        assert!(ReleaseGates::RELEASE.go_direct_poll());
    }

    #[cfg(feature = "test-seams")]
    #[test]
    fn test_seam_is_explicit_and_does_not_change_release_defaults() {
        assert!(
            ReleaseGates::tests_with_project_skills_catalog().project_skills_catalog(),
            "the test seam itself must stay usable"
        );
        assert!(
            !ReleaseGates::RELEASE.project_skills_catalog(),
            "compiling test seams must never change the release value"
        );
        assert!(ReleaseGates::tests_with_go_declarations().go_declarations());
        assert!(!ReleaseGates::tests_with_go_declarations().project_skills_catalog());
        assert!(ReleaseGates::RELEASE.go_declarations());
    }

    #[cfg(feature = "test-seams")]
    #[test]
    fn native_execution_release_gate_is_independent_of_previous_go_capabilities() {
        let previous = ReleaseGates::tests_without_go_native_execution();
        assert!(previous.go_direct_poll() && previous.go_execution());
        for gates in [
            previous,
            ReleaseGates::tests_with_go_off(),
            ReleaseGates::tests_with_go_declarations(),
            ReleaseGates::tests_with_go_execution(),
            ReleaseGates::tests_with_go_usage_poll(),
            ReleaseGates::tests_with_go_declarations_and_usage_poll(),
            ReleaseGates::tests_with_project_skills_catalog(),
        ] {
            assert!(!gates.go_native_execution());
        }
        let native = ReleaseGates::tests_with_go_native_execution();
        assert!(native.go_native_execution());
        assert!(!native.go_declarations());
        assert!(!native.go_execution());
        assert!(!native.go_usage_poll());
        assert!(!native.project_skills_catalog());
    }
}
