#include "Features/IModularFeatures.h"
#include "Modules/ModuleInterface.h"
#include "Modules/ModuleManager.h"
#include "WuBlueprintOpener.h"
#include "WuSourceCodeAccessor.h"

class FWuSourceCodeAccessModule final : public IModuleInterface
{
public:
	virtual void StartupModule() override
	{
		Accessor.Startup();
		IModularFeatures::Get().RegisterModularFeature(TEXT("SourceCodeAccessor"), &Accessor);
		BlueprintOpener.Startup();
	}

	virtual void ShutdownModule() override
	{
		BlueprintOpener.Shutdown();
		IModularFeatures::Get().UnregisterModularFeature(TEXT("SourceCodeAccessor"), &Accessor);
		Accessor.Shutdown();
	}

private:
	FWuSourceCodeAccessor Accessor;
	FWuBlueprintOpener BlueprintOpener;
};

IMPLEMENT_MODULE(FWuSourceCodeAccessModule, WuSourceCodeAccess);
