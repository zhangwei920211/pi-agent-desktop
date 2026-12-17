import { RegionPickerOverlay } from "@/components/honey/RegionPickerOverlay";
import { I18nProvider } from "@/hooks/useI18n";

export default function RegionPickerPage() {
  return (
    <I18nProvider>
      <RegionPickerOverlay />
    </I18nProvider>
  );
}
